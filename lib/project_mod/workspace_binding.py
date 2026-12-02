"""Conversation-to-lane workspace binding records.

Record resolution, atomic writes, and cleanup are backed by ``tofu-project-cli``
(``packages/tofu-project/src/workspace_meta.rs``).
"""
from __future__ import annotations

import dataclasses
import os
import time
from pathlib import Path

from lib.project_mod import _rust_bridge

SCHEMA_VERSION = 1
RECORD_DIR = 'tofu-workspaces'
_RECORD_SUFFIX = '.json'


@dataclasses.dataclass(frozen=True)
class Binding:
    """One conversation's bound lane of one canonical repository."""

    conversation: str
    canonical: Path
    root: Path
    branch: str
    user_id: int = 0


def _home() -> str | None:
    return os.environ.get('HOME')


def _to_binding(row: dict | None) -> Binding | None:
    if not row:
        return None
    return Binding(
        str(row['conversation']),
        Path(row['canonical']),
        Path(row['root']),
        str(row.get('branch') or ''),
        int(row.get('user_id') or 0),
    )


def common_dir(canonical) -> Path | None:
    res = _rust_bridge.call('wb_common_dir', {
        'canonical': os.fspath(canonical), 'home': _home(),
    })
    return Path(res) if res else None


def record_path(canonical, conversation: str) -> Path | None:
    res = _rust_bridge.call('wb_record_path', {
        'canonical': os.fspath(canonical),
        'conversation': str(conversation or ''),
        'home': _home(),
    })
    return Path(res) if res else None


def read_binding(canonical, conversation: str) -> Binding | None:
    res = _rust_bridge.call('wb_read', {
        'canonical': os.fspath(canonical),
        'conversation': str(conversation or ''),
        'home': _home(),
    })
    return _to_binding(res)


def write_binding(canonical, conversation: str, root, branch: str, *,
                  user_id: int = 0) -> Path:
    res = _rust_bridge.call('wb_write', {
        'canonical': os.fspath(canonical),
        'conversation': str(conversation or ''),
        'root': os.fspath(root),
        'branch': str(branch or ''),
        'user_id': int(user_id or 0),
        'now_s': int(time.time()),
        'home': _home(),
    })
    return Path(res)


def clear_binding(canonical, conversation: str) -> bool:
    return bool(_rust_bridge.call('wb_clear', {
        'canonical': os.fspath(canonical),
        'conversation': str(conversation or ''),
        'home': _home(),
    }))


def binding_for_root(canonical, root) -> Binding | None:
    res = _rust_bridge.call('wb_for_root', {
        'canonical': os.fspath(canonical),
        'root': os.fspath(root),
        'home': _home(),
    })
    return _to_binding(res)


def bound_roots(canonical, *, excluding: str = '') -> set[Path]:
    res = _rust_bridge.call('wb_bound_roots', {
        'canonical': os.fspath(canonical),
        'excluding': str(excluding or ''),
        'home': _home(),
    })
    return {Path(p) for p in res}


def clear_path_bindings(canonical, root) -> int:
    return int(_rust_bridge.call('wb_clear_path', {
        'canonical': os.fspath(canonical),
        'root': os.fspath(root),
        'home': _home(),
    }))
