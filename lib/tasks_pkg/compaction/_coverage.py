"""Name the Turn range an L2 summary folds and the cursor that recalls it (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge

logger = get_logger(__name__)


def summary_coverage(task, messages, folded):
    """Return ``{conversationId, firstTurnId, lastTurnId, throughReply, before?}`` or None."""
    if not isinstance(task, dict) or not task.get("convId") or not task.get("_turnId"):
        return None
    from lib.tasks_pkg.invocation import is_child_invocation

    if is_child_invocation(task) or task.get("_transientRuntime"):
        return None
    positions = {id(message): index for index, message in enumerate(messages)}
    folded_indices = [positions[id(message)] for message in folded if id(message) in positions]
    if not folded_indices:
        return None
    base = _rust_bridge.call(
        "coverage_compute_base",
        {
            "messages": list(messages),
            "folded_indices": folded_indices,
            "conv_id": str(task["convId"]),
        },
    )
    if not base:
        return None
    coverage = base["coverage"]
    anchor_is_user = bool(base.get("anchorIsUser"))
    try:
        from lib.tasks_pkg.manager import task_user_id
        from lib.turn_lifecycle import get_turn

        row = get_turn(task["convId"], coverage["lastTurnId"], user_id=task_user_id(task))
        ordinal = row.get("ordinal")
        if (row.get("laneId") or "main") == "main" and type(ordinal) is int and ordinal >= 0:
            reply = 1 if coverage["throughReply"] and anchor_is_user else 0
            coverage["before"] = ordinal + reply + 2
    except Exception as exc:
        logger.debug("[Compact] coverage cursor unavailable: %s", type(exc).__name__)
    return coverage
