#!/usr/bin/env python3
"""Delegate execution-control protocol rendering to ``tofu-xtask command-control``."""
from __future__ import annotations

from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from scripts.generated_rust import run_xtask_cli  # noqa: E402

CONTRACT = ROOT / 'contracts' / 'command_control_v1.json'
OUTPUT = ROOT / 'lib' / 'tasks_pkg' / 'generated_command_control.py'


def main(argv: list[str] | None = None) -> int:
    return run_xtask_cli('command-control', argv, root=ROOT, description=__doc__)


if __name__ == '__main__':
    raise SystemExit(main(sys.argv[1:]))
