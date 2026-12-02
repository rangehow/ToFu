"""Read-only decoding for persisted task-result metadata (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)


def extract_db_meta(row) -> dict:
    """Decode the metadata document stored with one task-result row."""
    raw = row["metadata"]
    if not raw:
        return {}
    if isinstance(raw, (bytes, bytearray)):
        raw = raw.decode("utf-8", errors="replace")
    res = _tail_call("chat.extract_db_meta", {"metadata": raw}, sanitize=True, strict=False)
    if res["error"] is not None:
        logger.warning(
            "[Chat] Failed to parse task metadata JSON (task_id=%s): %s",
            row["task_id"], res["error"],
        )
        return {}
    return res["meta"]


__all__ = ["extract_db_meta"]
