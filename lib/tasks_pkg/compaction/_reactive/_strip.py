"""Phase 0 / 0.5 payload-shrinking helpers for reactive compaction (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._constants import _WIRE_IMAGE_KEEP_TAIL
from lib.tasks_pkg.compaction._history import HISTORY_FIELD
from lib.tasks_pkg.compaction._tokens import _human_size

logger = get_logger(__name__)


def _strip_images_aggressive(
    messages: list, keep_tail: int = _WIRE_IMAGE_KEEP_TAIL
) -> tuple[int, int]:
    """Strip all ``image_url`` blocks except the most-recent ``keep_tail``."""
    plan = _rust_bridge.call(
        "reactive_plan_strip_images",
        {"messages": list(messages), "keep_tail": int(keep_tail)},
    )
    for m in plan["mutations"]:
        msg = messages[int(m["idx"])]
        msg["content"] = m["newContent"]
        if m.get("newHistory") is not None:
            msg[HISTORY_FIELD] = m["newHistory"]
    return int(plan["stripped"]), int(plan["bytesFreed"])


def _truncate_largest_message(
    messages: list, *, ceiling_chars: int
) -> tuple[int, int]:
    """Head+tail-truncate the single largest tool-result text in place."""
    plan = _rust_bridge.call(
        "reactive_plan_truncate_largest",
        {"messages": list(messages), "ceiling_chars": int(ceiling_chars)},
    )
    idx = int(plan["idx"])
    if idx < 0:
        return -1, 0
    messages[idx]["content"] = plan["newContent"]
    freed = int(plan["freed"])
    logger.warning(
        "[ReactiveCompact] In-place truncated largest message "
        "(idx=%d role=%s) %s → %s (~%d chars freed)",
        idx,
        messages[idx].get("role", "?"),
        _human_size(int(plan["origLen"])),
        _human_size(int(plan["newLen"])),
        freed,
    )
    return idx, freed
