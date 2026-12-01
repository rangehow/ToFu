"""Entry of a chaos node: delegates directly to the compiled Rust ``tofu-node`` binary.

``python -m tests.chaos.node_main <machine-id> <hostname> <container-id> [node args]``
execs Rust ``tofu-node --simulate-host <machine> <hostname> <container> [node args]``.
The legacy Python node implementation has been retired.
"""
from __future__ import annotations

import os
import subprocess
import sys

from tests.support.tofu_node import node_command


def main(argv: list[str] | None = None) -> None:
    args = list(sys.argv[1:] if argv is None else argv)
    if len(args) < 3:
        raise SystemExit('usage: python -m tests.chaos.node_main <machine> <hostname> <container> [args...]')
    cmd = node_command('--simulate-host', *args[:3], *args[3:])
    if os.name == 'posix':
        os.execv(cmd[0], cmd)
    raise SystemExit(subprocess.call(cmd))


if __name__ == '__main__':
    main()
