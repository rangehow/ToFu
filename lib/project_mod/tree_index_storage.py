"""Placement and evict-only disk retention for reconstructible project indexes.

Directory scanning and TTL/LRU ordering run in Rust (`tree_index_core.rs`).
"""
from __future__ import annotations

import hashlib
import os
from pathlib import Path
import time

from lib.project_mod import _rust_bridge
from runtime_guards import resolve_resource_budget
from serverctl_pkg.local_placement import (
    ensure_private_directory, has_free_space, index_cache_placement,
)

_TTL_SECONDS = 7 * 24 * 60 * 60
_ORPHAN_AGE_SECONDS = 24 * 60 * 60


def _process_is_gone(pid: int) -> bool:
    if os.name != 'posix':
        return False
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return True
    except (OSError, OverflowError):
        pass
    return False


def index_directory(sessions_directory: str) -> str:
    """Select local cache storage, keeping the legacy path when inapplicable."""
    placement = index_cache_placement(sessions_directory)
    if not placement.selected:
        return os.path.join(sessions_directory, 'project_indexes')
    identity = hashlib.sha256(os.fsencode(os.path.realpath(sessions_directory))).hexdigest()
    base = Path(placement.root)
    for path in (base, base / 'project-indexes', base / 'project-indexes' / identity):
        ensure_private_directory(path)
    return str(path)


def prepare_write(final: str, incoming_bytes: int, *, now: float | None = None) -> bool:
    """Best-effort TTL/LRU reclamation before one atomic cache publication."""
    target = Path(final)
    maximum = resolve_resource_budget(
        'TOFU_TREE_INDEX_DISK_MAX_MIB', minimum=1, maximum=4096) * 1024 * 1024
    if incoming_bytes > maximum:
        return False
    current = time.time() if now is None else now
    owner = os.getuid() if hasattr(os, 'getuid') else None
    try:
        scanned = _rust_bridge.call('tidx_storage_scan_dir', {
            'parent_dir': str(target.parent),
            'target_name': target.name,
            'owner_uid': owner,
            'now_s': float(current),
            'orphan_age_s': float(_ORPHAN_AGE_SECONDS),
        })
        if not scanned['ok']:
            return False
        for name, pid in scanned['stale_staging']:
            if _process_is_gone(int(pid)):
                (target.parent / name).unlink(missing_ok=True)
        total = int(scanned['total'])
        replacement = int(scanned['replacement'])
        for modified, name, size in scanned['entries']:
            if name == target.name:
                continue
            if (current - modified <= _TTL_SECONDS
                    and total - replacement + incoming_bytes <= maximum
                    and has_free_space(target.parent, incoming_bytes)):
                break
            try:
                (target.parent / name).unlink()
            except FileNotFoundError:
                pass
            total -= size
        return (total - replacement + incoming_bytes <= maximum
                and has_free_space(target.parent, incoming_bytes))
    except OSError:
        return False
