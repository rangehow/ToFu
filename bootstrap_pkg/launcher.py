"""Thin shim delegating bootstrap launcher supervision to Rust ``tofu bootstrap``.

Wave 7A retired the 575-line Python supervision and repair loop into
``packages/tofu-cli/src/bootstrap.rs``.
"""
from __future__ import annotations

import os
import subprocess
import sys

from runtime_guards import install_process_resource_defaults

from .env_reexec import BASE_DIR
from .runtime import resolve_tofu_binary

MAX_REPAIR_ROUNDS = 10


def _is_external_kill(rc: int) -> bool:
    """True when server.py died from SIGKILL (rc -9, or shell-style 137)."""
    return rc in (-9, 137)


def _bootstrap_child_env() -> dict[str, str]:
    env = os.environ.copy()
    env['TOFU_PROJECT_PATH'] = BASE_DIR
    install_process_resource_defaults(env)
    return env


def main(argv: list[str] | None = None) -> int:
    binary = resolve_tofu_binary(BASE_DIR)
    extra = list(sys.argv[1:] if argv is None else argv)
    cmd = [binary, 'bootstrap', '--project', BASE_DIR, '--python', sys.executable, *extra]
    env = _bootstrap_child_env()
    if argv is None:
        os.execve(binary, cmd, env)
    return int(subprocess.call(cmd, env=env))
