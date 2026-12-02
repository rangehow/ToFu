#!/usr/bin/env python3
"""healthcheck.py — thin exec shim delegating to the Rust ``tofu healthcheck`` binary.

Wave 6A retired the Python source-lint and runtime-probe implementation in favor
of the unified Rust ``tofu`` CLI (``packages/tofu-cli``). All storage authority
checks now run natively in Rust via ``tofu-sql-authority status`` and TofuDB/SQLite
root inspection.
"""
from __future__ import annotations

from collections.abc import Mapping
import os
from pathlib import Path
import shutil
import subprocess
import sys

from tofu_dotenv import read_dotenv_values

ROOT = Path(__file__).resolve().parent
BUILD_HINT = 'cargo build --release -p tofu-cli --bin tofu'


def resolve_tofu_binary(
    base_dir: Path = ROOT,
    environ: Mapping[str, str] | None = None,
) -> str:
    """Resolve the compiled Rust ``tofu`` executable or fail closed."""
    env = os.environ if environ is None else environ
    manager_override = str(env.get('TOFU_MANAGER_BINARY') or '').strip()
    if manager_override and manager_override != 'python':
        sibling = Path(manager_override).with_name('tofu')
        if sibling.is_file() and os.access(sibling, os.X_OK):
            return str(sibling)

    for candidate in (
        base_dir / 'target' / 'release' / 'tofu',
        base_dir / 'target' / 'debug' / 'tofu',
        base_dir / 'packages' / 'tofu-cli' / 'target' / 'release' / 'tofu',
        base_dir / 'packages' / 'tofu-cli' / 'target' / 'debug' / 'tofu',
    ):
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)

    from_path = shutil.which('tofu', path=env.get('PATH'))
    if from_path and os.path.isfile(from_path) and os.access(from_path, os.X_OK):
        return from_path

    raise RuntimeError(
        'Unified Rust CLI binary `tofu` not found. '
        f'Build it with `{BUILD_HINT}`.'
    )


def _preflight_dotenv(project: Path) -> None:
    """Surface corrupt .env via the canonical parser before delegating."""
    try:
        read_dotenv_values(project / '.env')
    except OSError as exc:
        sys.stderr.write(f'Warning: project .env could not be read: {exc}\n')


def main(argv: list[str] | None = None) -> int:
    args = sys.argv[1:] if argv is None else list(argv)
    try:
        binary = resolve_tofu_binary(ROOT)
    except RuntimeError as exc:
        sys.stderr.write(f'{exc}\n')
        return 1

    if not any(flag in args for flag in ('-h', '--help')):
        _preflight_dotenv(ROOT)

    cmd = [
        binary,
        'healthcheck',
        '--project',
        str(ROOT),
        '--python',
        sys.executable,
        '--strict-runtime-flags',
        *args,
    ]
    if argv is None:
        os.execv(binary, cmd)
    return int(subprocess.call(cmd))


if __name__ == '__main__':
    raise SystemExit(main())
