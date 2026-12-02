#!/usr/bin/env python3
"""Delegate storage.v2 validation and rendering to ``tofu-xtask storage-v2``.

Self-contained (does not import ``scripts/generated_rust.py``) so isolated
conflict-resolution checkouts that copy only this script and
``packages/tofu-xtask`` can rebuild outputs against their own ``ROOT``.
"""
from __future__ import annotations

import argparse
import os
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

SOURCE = ROOT / 'contracts' / 'storage_v2.json'
XTASK_MANIFEST = ROOT / 'packages' / 'tofu-xtask' / 'Cargo.toml'


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--check', action='store_true')
    args = parser.parse_args(argv)
    from serverctl_pkg.native_engine import resolve_cargo

    cargo, environment = resolve_cargo(os.environ, root=ROOT)
    if cargo is None:
        raise RuntimeError(
            'the storage.v2 renderer needs Rust: no cargo found '
            '(set CARGO_HOME/RUSTUP_HOME in the environment or .env)')
    command = [
        cargo, 'run', '--quiet', '--locked',
        '--manifest-path', str(XTASK_MANIFEST), '--',
        'storage-v2', '--root', str(ROOT),
    ]
    if args.check:
        command.append('--check')
    return subprocess.run(command, cwd=ROOT, env=environment, check=False).returncode


if __name__ == '__main__':
    raise SystemExit(main())
