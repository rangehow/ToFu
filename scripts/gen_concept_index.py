#!/usr/bin/env python3
"""Delegate cross-layer concept index generation to ``tofu-xtask concept-index``."""
from __future__ import annotations

import argparse
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from scripts.generated_rust import run_xtask  # noqa: E402


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--json', action='store_true', help='dump derived index as JSON to stdout')
    parser.add_argument('--check', action='store_true')
    args = parser.parse_args(argv)
    extra = [*(('--json',) if args.json else ()), *(('--check',) if args.check else ())]
    result = run_xtask('concept-index', args=extra, root=ROOT)
    if result.stdout:
        sys.stdout.write(result.stdout)
    if result.stderr:
        sys.stderr.write(result.stderr)
    return result.returncode


if __name__ == '__main__':
    raise SystemExit(main())
