"""File-history: per-file copy-backup store for round-by-round undo.

Tracks copy backups of assistant-touched files under ``<base>/.tofu/file-history/``
with an append-only ``snapshots.jsonl`` log backed by pure-Rust ``tofu-core-utils``.
"""
from __future__ import annotations

from lib.file_history.api import (
    detect_external_edits,
    diff_name_status,
    find_latest_snapshot_id,
    get_last_snapshot_id,
    is_enabled,
    list_history,
    make_snapshot,
    probe_enabled,
    restore_from,
    rewind_to,
    track_edit,
)

__all__ = [
    'is_enabled',
    'probe_enabled',
    'track_edit',
    'make_snapshot',
    'list_history',
    'diff_name_status',
    'find_latest_snapshot_id',
    'rewind_to',
    'restore_from',
    'detect_external_edits',
    'get_last_snapshot_id',
]
