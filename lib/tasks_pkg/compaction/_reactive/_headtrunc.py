"""Phase 4 last-resort head truncation — drop oldest non-system messages (Rust-backed)."""

from __future__ import annotations

from lib.log import audit_log, get_logger
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._tokens import _get_context_limit

logger = get_logger(__name__)


def _round_block_end(messages: list, start: int) -> int:
    """Exclusive end index of the PAIRING-SAFE drop unit starting at ``start``."""
    return int(
        _rust_bridge.call(
            "reactive_round_block_end",
            {"messages": list(messages), "start": int(start)},
        )
    )


def _strip_leading_orphan_tools(messages: list, system_end: int) -> int:
    """Remove any ``tool`` result at the head with no open ``tool_call`` parent."""
    res = _rust_bridge.call(
        "reactive_strip_leading_orphans",
        {"messages": list(messages), "system_end": int(system_end)},
    )
    removed = int(res["removed"])
    if removed:
        messages[:] = [messages[int(i)] for i in res["keptIndices"]]
        logger.warning(
            "[HeadTruncate] Pruned %d orphan tool result(s) left at "
            "the head after truncation (no parent tool_call)",
            removed,
        )
    return removed


def _head_truncate(
    messages: list,
    task: dict | None = None,
    byte_target: int | None = None,
    reported_token_count: int | None = None,
    *,
    token_target: int | None = None,
    event_name: str = "reactive_head_truncate",
) -> int:
    """Carry accepted state inside truncation and reconverge with its budget."""
    if (task or {}).get("aborted"):
        return 0
    from lib.tasks_pkg.context_composer.checklist import (
        carry_checklist_through_compaction,
    )

    carry_checklist_through_compaction(messages, task)
    options = dict(
        byte_target=byte_target,
        reported_token_count=reported_token_count,
        token_target=token_target,
        event_name=event_name,
    )
    dropped = _head_truncate_once(messages, task, **options)
    before = tuple(id(message) for message in messages)
    carry_checklist_through_compaction(messages, task)
    if before != tuple(id(message) for message in messages):
        dropped += _head_truncate_once(messages, task, **options)
    return dropped


def _required_composer_indices(messages: list) -> list[int]:
    from lib.tasks_pkg.context_composer.registry import block_spec

    required_indices: list[int] = []
    seen_blocks: set[str] = set()
    for idx in range(len(messages) - 1, -1, -1):
        message = messages[idx]
        if not (isinstance(message, dict) and message.get("_contextComposer") and message.get("_isMeta")):
            continue
        is_req = False
        for block in message.get("_contextBlocks") or ():
            block_id = block.get("id") if isinstance(block, dict) else None
            if not isinstance(block_id, str) or block_id in seen_blocks:
                continue
            seen_blocks.add(block_id)
            spec = block_spec(block_id)
            if spec is not None and spec.required:
                is_req = True
        if is_req:
            required_indices.append(idx)
    return required_indices


def _head_truncate_once(
    messages: list,
    task: dict | None = None,
    byte_target: int | None = None,
    reported_token_count: int | None = None,
    *,
    token_target: int | None = None,
    event_name: str = "reactive_head_truncate",
) -> int:
    """Last-resort head truncation: drop the oldest non-system messages."""
    context_limit = _get_context_limit(task) if byte_target is None else 0
    plan = _rust_bridge.call(
        "reactive_plan_head_truncate",
        {
            "messages": list(messages),
            "required_composer_indices": _required_composer_indices(messages),
            "byte_target": int(byte_target) if byte_target is not None else None,
            "reported_token_count": (
                int(reported_token_count) if reported_token_count is not None else None
            ),
            "token_target": int(token_target) if token_target is not None else None,
            "context_limit": int(context_limit),
        },
    )
    dropped = int(plan["dropped"])
    if dropped:
        messages[:] = [messages[int(i)] for i in plan["keptIndices"]]
        if int(plan.get("orphanRemoved") or 0):
            logger.warning(
                "[HeadTruncate] Pruned %d orphan tool result(s) left at "
                "the head after truncation (no parent tool_call)",
                int(plan["orphanRemoved"]),
            )
        if plan["mode"] == "byte_target":
            wire_now = int(plan["wireNow"])
            logger.warning(
                "[HeadTruncate] Dropped %d oldest messages by byte target "
                "(wire now %.1fMB, target %.1fMB)",
                dropped,
                wire_now / 1048576,
                int(byte_target) / 1048576,
            )
            audit_log(
                event_name,
                conv=(task.get("convId", "") if task else ""),
                dropped_msgs=dropped,
                mode="byte_target",
                wire_mb=round(wire_now / 1048576, 2),
            )
        else:
            tokens_after = int(plan["tokensAfter"])
            target_measure = int(plan["targetMeasure"])
            logger.warning(
                "[HeadTruncate] Dropped %d oldest messages to fit context "
                "(tokens now ~%d, target ~%d, supplied_count=%s)",
                dropped,
                tokens_after,
                target_measure,
                f"{reported_token_count:,}" if reported_token_count else "n/a",
            )
            audit_log(
                event_name,
                conv=(task.get("convId", "") if task else ""),
                dropped_msgs=dropped,
                mode="token_target",
                tokens_after=tokens_after,
                target=target_measure,
            )
    return dropped
