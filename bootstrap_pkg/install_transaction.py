"""Thin shim delegating transactional install commit/cleanup to Rust ``tofu install tx``.

Wave 7A retired the Python commit & rollback implementation into
``packages/tofu-cli/src/install_tx.rs``. Self-contained stdlib-only so
installer fixtures copying this file standalone continue to work.
"""
from __future__ import annotations

import os
from pathlib import Path
import shutil
import subprocess

BUILD_HINT = 'cargo build --release -p tofu-cli --bin tofu'


def _resolve_tofu() -> str:
    root = Path(__file__).resolve().parent.parent
    override = (os.environ.get('TOFU_MANAGER_BINARY') or '').strip()
    if override and override != 'python':
        sibling = Path(override).with_name('tofu')
        if sibling.is_file() and os.access(sibling, os.X_OK):
            return str(sibling)
    for cand in (
        root / 'target' / 'release' / 'tofu',
        root / 'target' / 'debug' / 'tofu',
        root / 'packages' / 'tofu-cli' / 'target' / 'release' / 'tofu',
        root / 'packages' / 'tofu-cli' / 'target' / 'debug' / 'tofu',
    ):
        if cand.is_file() and os.access(cand, os.X_OK):
            return str(cand)
    found = shutil.which('tofu')
    if found and os.path.isfile(found) and os.access(found, os.X_OK):
        return found
    raise RuntimeError(f'Unified Rust CLI binary `tofu` not found. Build it with `{BUILD_HINT}`.')


def commit(root: Path) -> None:
    res = subprocess.run(
        [_resolve_tofu(), 'install', 'tx', 'commit', '--root', str(root)],
        capture_output=True, text=True,
    )
    if res.returncode != 0:
        raise ValueError((res.stderr or res.stdout).strip() or 'installation commit failed')


def discard_candidates(root: Path, candidates: list[Path]) -> None:
    res = subprocess.run(
        [_resolve_tofu(), 'install', 'tx', 'discard', '--root', str(root), '--',
         *(str(c) for c in candidates)],
        capture_output=True, text=True,
    )
    if res.returncode != 0:
        raise ValueError((res.stderr or res.stdout).strip() or 'candidate cleanup failed')
