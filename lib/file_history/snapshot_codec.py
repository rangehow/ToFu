"""Pure snapshot-log v2 delta codec (delegated to pure-Rust ``tofu-core-utils``)."""
from __future__ import annotations

from typing import Any

from lib.error_envelope import _rust_bridge

SNAPSHOT_STORAGE_VERSION = 2
SNAPSHOT_DELTA_ANCHOR_EVERY = 64
MIN_DELTA_SAVINGS_BYTES = 128


def compact_json_bytes(payload: dict) -> bytes:
    """Return the canonical compact UTF-8 representation used by JSONL."""
    return str(_rust_bridge.call('fh_compact_json_bytes', {'payload': payload})).encode('utf-8')


def encode_snapshot_record(record: dict, previous_record: dict | None, delta_depth: int) -> tuple[dict, int]:
    """Return ``(stored_record, new_delta_depth)``."""
    res = _rust_bridge.call('fh_encode_snapshot_record', {
        'record': record, 'previous_record': previous_record, 'delta_depth': int(delta_depth),
        'anchor_every': SNAPSHOT_DELTA_ANCHOR_EVERY, 'min_delta_savings': MIN_DELTA_SAVINGS_BYTES,
    })
    return res['stored'], int(res['delta_depth'])


def materialize_snapshot_record(
    stored_record: Any, base_id: str | None, base_files: dict[str, Any] | None, delta_depth: int,
) -> tuple[dict, str, dict[str, Any], int] | None:
    """Materialize one stored row, or return ``None`` for a broken row."""
    res = _rust_bridge.call('fh_materialize_snapshot_record', {
        'stored_record': stored_record, 'base_id': base_id,
        'base_files': base_files, 'delta_depth': int(delta_depth),
    })
    if res is None:
        return None
    return res['materialized'], res['snapshot_id'], res['files'], int(res['delta_depth'])


def build_reverse_files_delta(previous_files: dict[str, Any] | None, current_files: dict[str, Any]) -> dict | None:
    """Encode the small patch that reconstructs the preceding file map."""
    return _rust_bridge.call('fh_build_reverse_files_delta', {
        'previous_files': previous_files, 'current_files': current_files,
    })


def apply_files_delta(files: dict[str, Any], delta: Any) -> dict | None:
    """Apply a cache delta to a copy of ``files``; reject malformed input."""
    return _rust_bridge.call('fh_apply_files_delta', {'files': files, 'delta': delta})
