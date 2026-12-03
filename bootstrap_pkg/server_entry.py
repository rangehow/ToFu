"""Retired pre-import server entry.

Historical role: hand a human ``python server.py`` launch to the lifecycle
manager before importing the Python application. The production server is now
the Rust ``tofu-server`` composition; ``server.py`` is a pure exec shim and no
longer imports this module. Callers that still import it keep a fail-closed
exec path: resolve the compiled binary and replace this process with
``tofu-server serve``. No Python application or lifecycle logic lives here.

Build the binary with:
    cargo build --release --manifest-path packages/tofu-server/Cargo.toml
"""
from __future__ import annotations

import os
import sys


def delegate_server_start(server_args: list[str]) -> None:
    """Exec the Rust serving binary; never hand off to a Python server."""
    # Importing the shim does not exec anything: execv runs only in its main().
    import server as server_shim

    try:
        binary = server_shim.resolve_server_binary()
        argv = server_shim.server_argv(server_args)
    except (RuntimeError, ValueError) as exc:
        raise SystemExit(f'bootstrap_pkg.server_entry: {exc}') from None
    os.environ.setdefault('TOFU_PROJECT_PATH', server_shim.BASE_DIR)
    os.execv(binary, [binary, *argv])
    sys.stderr.write('bootstrap_pkg.server_entry: execv returned unexpectedly\n')
    raise SystemExit(127)


def load_early_resource_environment() -> None:
    """Retained import surface; the Rust composition owns its own process env.

    Reading the project ``.env`` before a Python application imported anything
    was a Python-import-time concern. Nothing in the serving path calls this
    now, so it stays a no-op instead of pretending to configure Rust.
    """
    return None
