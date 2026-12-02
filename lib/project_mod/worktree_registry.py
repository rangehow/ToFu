"""Answer worktree-registry questions from Git's registry files, not a full listing.

Registry reading and path matching are backed by ``tofu-project-cli``
(``packages/tofu-project/src/workspace_meta.rs``).
"""
from __future__ import annotations

import os
from pathlib import Path

from lib.project_mod import _rust_bridge

_DOT_GIT = '/.git'


def main_worktree(common_dir: str | os.PathLike) -> Path:
    return Path(_rust_bridge.call('wt_main_worktree', {'common_dir': os.fspath(common_dir)}))


def has_main_checkout(common_dir: str | os.PathLike) -> bool:
    return bool(_rust_bridge.call('wt_has_main_checkout', {'common_dir': os.fspath(common_dir)}))


def registered_worktrees(common_dir: str | os.PathLike) -> list[Path]:
    res = _rust_bridge.call('wt_registered_worktrees', {'common_dir': os.fspath(common_dir)})
    return [Path(p) for p in res]


def is_registered(common_dir: str | os.PathLike, path: str | os.PathLike) -> bool:
    return bool(_rust_bridge.call('wt_is_registered', {
        'common_dir': os.fspath(common_dir), 'path': os.fspath(path),
    }))


def worktree_with_branch(common_dir: str | os.PathLike, ref: str) -> Path | None:
    res = _rust_bridge.call('wt_worktree_with_branch', {
        'common_dir': os.fspath(common_dir), 'ref': ref,
    })
    return Path(res) if res else None
