"""Durable task checkpoints and scheduler terminal bookkeeping.

Conversation transcripts are not synchronized here.  A conversation-backed
executor is bound to one durable attempt, and ``manager._events.append_event``
records every visible update through ``turn.event.record`` before publishing
it.  Keeping a second messages-array writer in the task manager previously
created the stale-tail, placeholder, translation-regraft, and whole-document
CAS failure families.

Entry points:
  * ``checkpoint_task_partial`` persists executor recovery state.
  * ``_update_proactive_execution_status`` settles scheduler bookkeeping.

Dependencies are deliberately one-way: this module may persist task rows and
call the scheduler repository, but it never reads or writes a conversation.
"""

from __future__ import annotations

import json
from datetime import datetime

from lib.conversation_sync.attempt_identity import is_conversation_attempt
from lib.conversation_sync.settled_rows import json_array_text
from lib.error_envelope import to_json as _error_to_json
from lib.log import get_logger, task_log_tag
from lib.tasks_pkg.manager._events import snapshot_task_text
from lib.tasks_pkg.manager._persist import (
    _merge_tool_rounds,
    _task_result_segments_json,
    _tool_rounds_have_dedicated_home,
    _upsert_task_row,
    terminal_state_log_summary,
)
from lib.tasks_pkg.manager.runtime import chat_task_runtime
from lib.tasks_pkg.segments import _rust_bridge
from lib.tasks_pkg.segments._types import LIVE_ROUND_STATUSES


logger = get_logger(__name__)


def _update_proactive_execution_status(task: dict) -> None:
    """Settle the scheduler record that launched ``task``.

    This callback is owner-scoped and updates a record only when its current
    ``last_execution_task_id`` still names this executor.  A later execution
    therefore cannot be overwritten by a delayed terminal callback.
    """
    task_id = str(task.get("id") or "")
    if not task_id:
        return
    try:
        from lib.scheduler.manager import get_scheduler
        from lib.tasks_pkg.manager._registry import task_user_id

        owner_user_id = int(task_user_id(task))
        scheduler = get_scheduler()
        execution_status = (
            "ok" if task.get("status") == "done" and not task.get("error") else "error"
        )
        scheduler.settle_execution(task_id, user_id=owner_user_id,
                                   status=execution_status, now=datetime.now().isoformat())
    except Exception:
        logger.warning(
            "[Scheduler] Failed to settle execution task=%s",
            task_log_tag(task_id),
            exc_info=True,
        )


def _has_inflight_round(task: dict) -> bool:
    """Return whether a tool round is still live and needs a checkpoint."""
    rounds = (task.get("_checkpointToolRounds") or []) + (
        task.get("toolRounds") or []
    )
    live_statuses = LIVE_ROUND_STATUSES
    return any(
        isinstance(round_record, dict)
        and round_record.get("status") in live_statuses
        for round_record in rounds
    )


def refresh_segment_mirror(task: dict, merged_tool_rounds: list | None = None) -> None:
    """Rebuild the in-memory ``segments`` mirror the Turn projection copies on its next event.

    The mirror places prose between tool cards. It is replaced wholesale, never
    edited, so settled items are shared with the previous mirror.
    """
    try:
        from lib.conversation_sync.settled_rows import settle_items
        from lib.tasks_pkg.segments import assemble_segments

        merged = _merge_tool_rounds(task) if merged_tool_rounds is None else merged_tool_rounds
        task["segments"] = settle_items(
            assemble_segments(task, merged=merged), previous=task.get("segments"))
    except Exception:
        logger.warning(
            "[Checkpoint %s] Segment assembly failed",
            task_log_tag(str(task.get("id") or "")),
            exc_info=True,
        )


def checkpoint_task_partial(task: dict, force: bool = False, *, sampled: bool = False):
    """Persist executor recovery state without mutating the transcript.

    The turn event bridge owns the visible projection.  This checkpoint is a
    separate execution-recovery record used by polling and crash diagnostics.
    ``force`` preserves tool-only work before any prose has been produced.
    A ``sampled`` checkpoint (each round end) copies progress and never waits
    for a durability fence. A conversation attempt's Turn already commits that
    progress through the ordered event bridge, and readers of its row read that
    Turn (``durable_chat_replay``), so a sampled checkpoint of one writes no
    row: it only refreshes the segment mirror. The provider boundary takes no
    checkpoint for any task; it only refreshes the mirror. A recovery boundary
    (``code_exec``) keeps its fenced write; authoritative
    event/interaction/terminal barriers retain their own owner.
    """
    content, thinking, content_epoch = snapshot_task_text(task)
    todo_state = None
    if task.get("_todoState"):
        from lib.tools.todo import public_todo_state
        todo_state = public_todo_state(task["_todoState"])
    from lib.tasks_pkg.event_delivery import delivery_lane_for
    lane = delivery_lane_for(task)
    plan = _rust_bridge.call(
        "manager.plan_partial_checkpoint",
        {
            "has_content": bool(content),
            "has_thinking": bool(thinking),
            "force": bool(force),
            "has_inflight_round": _has_inflight_round(task),
            "sampled": bool(sampled),
            "is_conversation_attempt": is_conversation_attempt(task),
            "content_epoch": content_epoch,
            "turn_id": task.get("_turnId") or "",
            "attempt_id": task.get("_attemptId") or "",
            "model": task.get("model"),
            "preset": task.get("preset"),
            "thinking_depth": task.get("thinkingDepth"),
            "todo_state": todo_state,
            "has_lane": lane is not None,
        },
        sanitize=True,
    )
    if plan["action"] == "skip_empty":
        return None

    task_id = str(task.get("id") or "")
    conversation_id = str(task.get("convId") or "")
    merged_tool_rounds = _merge_tool_rounds(task)
    refresh_segment_mirror(task, merged_tool_rounds)
    if plan["action"] == "mirror_only":
        return None

    checkpoint_owned = True
    try:
        tool_rounds_json = (
            None
            if _tool_rounds_have_dedicated_home(task)
            # Settled rounds keep their text: each checkpoint encodes live rows.
            else json_array_text(merged_tool_rounds)
        )
        metadata = dict(plan["metadata"])
        segments_json = _task_result_segments_json(task)
        error_json = (
            _error_to_json(task["error"])
            if task.get("error") is not None
            else None
        )
        checkpoint_payload = dict(
            content=content, thinking=thinking, status="running",
            error_json=error_json, tr_json=tool_rounds_json,
            meta_json=json.dumps(metadata, ensure_ascii=False),
            segments_json=segments_json,
        )
        if plan["delivery_mode"] == "fenced_lane":
            # Recovery boundaries keep their durability fence. Only sampled
            # checkpoints may lag execution.
            from lib.tasks_pkg.event_delivery import flush_task_events
            with lane.producer_lock:
                flush_task_events(task)
                checkpoint_owned = _upsert_task_row(task, conversation_id, **checkpoint_payload)
        elif lane is not None:
            from lib.tasks_pkg.event_delivery import coordinator, retained_snapshot_bytes
            def save_checkpoint():
                try:
                    _upsert_task_row(task, conversation_id, **checkpoint_payload)
                except Exception:
                    # Partial checkpoints have always been best-effort. The
                    # ordered Turn/event commit remains the durable authority.
                    logger.warning('[Checkpoint %s] Background recovery checkpoint failed',
                                   task_log_tag(task_id), exc_info=True)
            with lane.producer_lock:
                coordinator().submit(lane, -1,
                    retained_snapshot_bytes(checkpoint_payload), save_checkpoint, lambda: None)
        else:
            checkpoint_owned = _upsert_task_row(task, conversation_id, **checkpoint_payload)
        logger.debug(
            "[Checkpoint %s] %s executor state: content=%d thinking=%d",
            task_log_tag(task_id),
            plan["log_verb"],
            len(content),
            len(thinking),
        )
    except Exception:
        logger.warning(
            "[Checkpoint %s] Failed to persist executor state",
            task_log_tag(task_id),
            exc_info=True,
        )
        if task.get("finishReason"):
            logger.warning(
                "[Checkpoint %s] Terminal metadata was not persisted: %s",
                task_log_tag(task_id),
                terminal_state_log_summary(task, persisted=False),
            )

    if checkpoint_owned is False:
        logger.warning(
            "[Checkpoint %s] Rejected by the recovery/terminal ownership fence",
            task_log_tag(task_id),
        )
        return False

    concurrent_tasks = [
        (task_log_tag(other.get("id")), str(other.get("convId") or ""))
        for other in chat_task_runtime.snapshot()
        if other.get("status") in ("pending", "running")
        and other.get("id") != task_id
    ]
    if concurrent_tasks:
        logger.debug(
            "[Checkpoint %s] %d other executor(s) are live "
            "(pending/running): %s",
            task_log_tag(task_id),
            len(concurrent_tasks),
            concurrent_tasks,
        )
    return True


__all__ = ["checkpoint_task_partial", "refresh_segment_mirror", "_update_proactive_execution_status"]
