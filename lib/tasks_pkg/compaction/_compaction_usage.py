# HOT_PATH
"""Per-conversation accumulator for LLM usage spent *inside* compaction (Rust-backed)."""

from __future__ import annotations

import threading

from lib.cost import canonicalize_usage_cache_keys, merge_usage_totals
from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge

logger = get_logger(__name__)

_lock = threading.Lock()
_MAX_CALL_ROWS = 16


class _UsageStoreView:
    """Read-only view of the Rust-owned compaction usage store."""

    def __len__(self) -> int:
        with _lock:
            return int(_rust_bridge.call("usage_len", {}))

    def __iter__(self):
        with _lock:
            keys = list(_rust_bridge.call("usage_keys", {}))
        return iter(keys)

    def __contains__(self, key: object) -> bool:
        if not isinstance(key, str) or not key:
            return False
        with _lock:
            return bool(_rust_bridge.call("usage_get", {"conv_id": key}))

    def __getitem__(self, key: str) -> dict:
        with _lock:
            val = _rust_bridge.call("usage_get", {"conv_id": key})
        if not val:
            raise KeyError(key)
        return dict(val)


_usage = _UsageStoreView()


def record_compaction_usage(
    conv_id: str, usage: dict | None, kind: str = "summary"
) -> None:
    """Add one compaction LLM call's ``usage`` to the conversation's tally."""
    if not conv_id or not isinstance(usage, dict):
        return
    with _lock:
        canonicalize_usage_cache_keys(usage)
        current = _rust_bridge.call("usage_get", {"conv_id": conv_id}) or {}
        merged = merge_usage_totals(current, usage)
        _rust_bridge.call(
            "usage_record",
            {
                "conv_id": conv_id,
                "usage": dict(usage),
                "merged_totals": merged,
                "kind": str(kind or "summary"),
            },
        )
    logger.info(
        "[CompactUsage] conv=%s +%s call: prompt=%s completion=%s",
        conv_id if conv_id else "?",
        kind,
        usage.get("prompt_tokens") or usage.get("input_tokens"),
        usage.get("completion_tokens") or usage.get("output_tokens"),
    )


def merge_compaction_usage_into_total(
    main_usage: dict | None, compaction_usage: dict | None
) -> dict:
    """Return one settled bill without mutating either source ledger."""
    public_compaction_usage = {
        key: value
        for key, value in (compaction_usage or {}).items()
        if key not in {"n_calls", "calls", "timing"}
    }
    return merge_usage_totals(main_usage, public_compaction_usage)


def get_compaction_usage(conv_id: str) -> dict:
    """Return a copy of the accumulated compaction usage for ``conv_id``."""
    if not conv_id:
        return {}
    with _lock:
        return dict(_rust_bridge.call("usage_get", {"conv_id": conv_id}) or {})


def pop_compaction_usage(conv_id: str) -> dict:
    """Return AND clear the accumulated compaction usage for ``conv_id``."""
    if not conv_id:
        return {}
    with _lock:
        return dict(_rust_bridge.call("usage_pop", {"conv_id": conv_id}) or {})


def reset_compaction_usage(conv_id: str) -> None:
    """Drop a conversation's compaction-usage tally (call on conv reset)."""
    if not conv_id:
        return
    with _lock:
        _rust_bridge.call("usage_reset", {"conv_id": conv_id})
