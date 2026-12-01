#!/usr/bin/env python3
"""Delegate browser orchestration wire-format rendering to ``tofu-xtask orchestration-wire-formats``."""
from __future__ import annotations

import os
from pathlib import Path
import sys

ROOT = os.path.normpath(os.path.join(os.path.dirname(__file__), '..'))
if ROOT not in sys.path:
    sys.path.insert(0, ROOT)

from scripts.generated_rust import run_xtask_cli, run_xtask_stdout  # noqa: E402

TYPESCRIPT_OUTPUT = os.path.join(
    ROOT, 'frontend', 'src', 'features', 'orchestration', 'wire-formats.generated.ts')


def render_typescript() -> str:
    return run_xtask_stdout('orchestration-wire-formats', args=('--emit-stdout',), root=Path(ROOT))


def main(argv: list[str] | None = None) -> int:
    return run_xtask_cli('orchestration-wire-formats', argv, root=Path(ROOT), description=__doc__)


if __name__ == '__main__':
    raise SystemExit(main())
