#!/usr/bin/env python3
"""Delegate native execution contract rendering to ``tofu-xtask rust-execution-contract``."""
from __future__ import annotations

from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from scripts.generated_rust import run_xtask_cli  # noqa: E402


def main(argv: list[str] | None = None) -> int:
    return run_xtask_cli('rust-execution-contract', argv, root=ROOT, description=__doc__)


if __name__ == '__main__':
    raise SystemExit(main())
