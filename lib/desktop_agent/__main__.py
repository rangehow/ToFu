"""CLI entry point — ``python -m lib.desktop_agent [args]``.

Kept separate from ``__init__`` so that a bare ``import lib.desktop_agent``
never parses argv or starts the polling loop. Prefers the compiled Rust
``tofu-node`` binary whenever :func:`lib.desktop_wire.node_protocol.node_command`
resolves one, falling back to the legacy Python loop only when no Rust binary
is available.
"""

from __future__ import annotations

import os
import subprocess
import sys

from lib.desktop_agent._run import main
from lib.desktop_wire.node_protocol import node_command
from lib.log import get_logger

logger = get_logger(__name__)


def run_cli(argv: list[str] | None = None) -> None:
    """Launch the Rust ``tofu-node`` binary by default, or fall back to Python."""
    args = list(sys.argv[1:] if argv is None else argv)
    cmd = node_command(*args)
    if cmd is not None:
        logger.debug('Delegating desktop node CLI to Rust binary: %s', cmd[0])
        if os.name == 'posix':
            os.execv(cmd[0], cmd)
            return
        raise SystemExit(subprocess.call(cmd))
    main(args)


if __name__ == '__main__':
    run_cli()
