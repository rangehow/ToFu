#!/usr/bin/env python3
"""Delegate pinned tiktoken rank table rendering to ``tofu-xtask native-token-rank-tables``."""
from __future__ import annotations

import argparse
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from scripts.generated_rust import run_xtask  # noqa: E402


def generate(source_dir: Path, check: bool = False) -> None:
    args = ['--source-dir', str(source_dir)]
    if check:
        args.append('--check')
    result = run_xtask('native-token-rank-tables', args=args, root=ROOT)
    if result.returncode != 0:
        raise ValueError(result.stderr.strip() or 'native-token-rank-tables failed')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--source-dir', type=Path, required=True)
    parser.add_argument('--check', action='store_true')
    parsed = parser.parse_args()
    generate(parsed.source_dir, parsed.check)
