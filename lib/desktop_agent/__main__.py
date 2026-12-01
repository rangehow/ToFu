"""CLI entry point — ``python -m lib.desktop_agent [args]``.

Kept separate from ``__init__`` so that a bare ``import lib.desktop_agent``
never parses argv or spawns a process. Always delegates to the compiled Rust
``tofu-node`` binary resolved by :func:`lib.desktop_wire.node_protocol.node_command`,
failing closed with :class:`lib.desktop_wire.node_protocol.RustNodeBinaryError`
when no binary is available.
"""

from __future__ import annotations

import os
import subprocess
import sys

from lib.desktop_wire.node_protocol import RustNodeBinaryError, node_command
from lib.log import get_logger

logger = get_logger(__name__)


def run_cli(argv: list[str] | None = None) -> None:
    """Launch the Rust ``tofu-node`` binary, failing closed if unavailable."""
    args = list(sys.argv[1:] if argv is None else argv)
    cmd = node_command(*args)
    if cmd is None:
        raise RustNodeBinaryError(
            'Rust tofu-node binary not found; build packages/tofu-node '
            '(cargo build --release --manifest-path packages/tofu-node/Cargo.toml '
            '--bin tofu-node) or place tofu-node on PATH.'
        )
    logger.debug('Delegating desktop node CLI to Rust binary: %s', cmd[0])
    if os.name == 'posix':
        os.execv(cmd[0], cmd)
        return
    raise SystemExit(subprocess.call(cmd))


if __name__ == '__main__':
    run_cli()
