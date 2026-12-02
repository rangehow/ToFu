# HOT_PATH
"""Phase B — compress cold tool results (Rust-backed)."""

from __future__ import annotations

import json

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._builtin_steps._shared import _log_id
from lib.tasks_pkg.compaction._steps import CompactionContext, register_step
from lib.tasks_pkg.compaction._tokens import _estimate_msg_tokens  # noqa: F401

logger = get_logger(__name__)


def _find_paired_assistant(messages: list, tool_idx: int) -> int | None:
    """Walk backward from a tool index to its paired assistant(tool_calls) message."""
    res = _rust_bridge.call(
        "step_find_paired_assistant",
        {"messages": messages, "tool_idx": int(tool_idx)},
    )
    return int(res) if res is not None else None


def _newest_tool_batch_indices(messages: list, tool_indices: list[int]) -> set[int]:
    """Return the latest assistant(tool_calls) batch's result indices."""
    res = _rust_bridge.call(
        "step_newest_tool_batch",
        {"messages": messages, "tool_indices": [int(i) for i in tool_indices]},
    )
    return {int(i) for i in res}


def _is_compacted_tool_content(content) -> bool:
    """True for a result already replaced by an L1 or archive placeholder."""
    if not isinstance(content, str):
        return False
    return bool(
        _rust_bridge.call("step_is_compacted_tool_content", {"content": content})
    )


def _call_identities(messages: list) -> dict[str, tuple[str, str]]:
    """Map each assistant tool-call id to its tool name and canonical arguments."""
    raw = _rust_bridge.call("step_call_identities", {"messages": messages})
    return {str(k): (str(v[0]), str(v[1])) for k, v in raw.items()}


def _refetched_tool_result_indices(
    messages: list, tool_indices: list[int]
) -> set[int]:
    """Newest live result of each call whose earlier copy was compacted."""
    res = _rust_bridge.call(
        "step_refetched_tool_results",
        {"messages": messages, "tool_indices": [int(i) for i in tool_indices]},
    )
    return {int(i) for i in res}


def _hot_tool_result_indices(
    ctx: CompactionContext, tool_indices: list[int]
) -> set[int]:
    """Select a count- and token-bounded hot tail plus the newest batch."""
    if not tool_indices:
        return set()
    res = _rust_bridge.call(
        "step_hot_tool_results",
        {
            "messages": ctx.messages,
            "tool_indices": [int(i) for i in tool_indices],
            "count_limit": max(0, int(ctx.constants.MICRO_HOT_TAIL)),
            "token_limit": max(
                0, int(getattr(ctx.constants, "MICRO_HOT_TAIL_TOKENS", 48_000))
            ),
            "keep_refetched_results": bool(ctx.keep_refetched_results),
        },
    )
    return {int(i) for i in res}


def _disk_archive_placeholder(
    ctx: CompactionContext, msg: dict, content, tool_name: str
) -> str | None:
    task = ctx.task if isinstance(ctx.task, dict) else None
    if task is None or ctx.dry_run:
        return None
    try:
        from lib.tasks_pkg.compaction._persist import _persist_to_disk

        raw = (
            content
            if isinstance(content, str)
            else json.dumps(content, ensure_ascii=False, sort_keys=True)
        )
        tool_call_id = str(msg.get("tool_call_id") or "")
        placeholder = _persist_to_disk(raw, tool_name, tool_call_id, ctx.conv_id)
        if not isinstance(placeholder, str) or "[Persisted to:" not in placeholder:
            logger.warning(
                "[L1] evidence archive for %s returned no durable "
                "reference; using the normal compact placeholder",
                tool_name,
            )
            return None
        task.setdefault("_contextEvidenceArchives", []).append(
            {
                "toolName": tool_name,
                "toolCallId": tool_call_id,
                "contentChars": len(raw),
                "reference": placeholder.splitlines()[0] if placeholder else "",
            }
        )
        return placeholder
    except Exception as exc:
        logger.warning("[L1] evidence archive failed for %s: %s", tool_name, exc)
        return None


@register_step("compact_tool_results")
def compact_tool_results(ctx: CompactionContext) -> int:
    """Compress cold tool results outside the hot tail."""
    from lib.tasks_pkg.compaction._evidence import (
        COMPACTED_OBSERVATION_FIELD,
        retain_compacted_observation,
    )
    from lib.tasks_pkg.compaction._ownership import compaction_owner_key
    from lib.tasks_pkg.tool_dispatch._labels import artifact_reader_callable

    _c = ctx.constants
    messages = ctx.messages
    conv_id = ctx.conv_id
    task = ctx.task if isinstance(ctx.task, dict) else None

    evidence_ledger_enabled = False
    if task is not None and not ctx.dry_run:
        try:
            from lib.context_experiment_flags import normalize_context_experiment_flags

            evidence_ledger_enabled = bool(
                normalize_context_experiment_flags(task.get("config") or {})[
                    "compaction"
                ]["evidenceLedger"]
            )
        except Exception as exc:
            logger.debug("[L1] evidenceLedger flag check failed: %s", exc)

    # Pass task.toolRounds only when skill retention or canonical artifact
    # notes can actually match a live tool message (avoids touching durable
    # round lists on steady-state no-op passes).
    has_skill_msg = False
    has_uncompacted_tool = False
    for m in messages:
        if isinstance(m, dict) and m.get("role") == "tool":
            c = m.get("content")
            if isinstance(c, str):
                if c.startswith("Skill loaded:"):
                    has_skill_msg = True
                if not ((c.startswith("[") and "compacted" in c[:80]) or c.startswith("[Persisted to:")):
                    has_uncompacted_tool = True
            elif isinstance(c, list):
                has_uncompacted_tool = True

    reader_callable = bool(artifact_reader_callable(task if task is not None else {}))
    need_rounds = has_skill_msg or (has_uncompacted_tool and reader_callable)
    rust_task = None
    if task is not None:
        rust_task = {
            "config": task.get("config") or {},
            "toolRounds": (task.get("toolRounds") or []) if need_rounds else [],
            "_checkpointToolRounds": (
                (task.get("_checkpointToolRounds") or []) if has_skill_msg else []
            ),
        }

    plan = _rust_bridge.call(
        "step_plan_compact_tool_results",
        {
            "messages": messages,
            "task": rust_task,
            "owner_key": compaction_owner_key(task),
            "micro_hot_tail": max(0, int(_c.MICRO_HOT_TAIL)),
            "micro_hot_tail_tokens": max(
                0, int(getattr(_c, "MICRO_HOT_TAIL_TOKENS", 48_000))
            ),
            "micro_compact_threshold": max(0, int(_c.MICRO_COMPACT_THRESHOLD)),
            "image_tokens_default": max(0, int(_c._IMAGE_TOKENS_DEFAULT)),
            "cache_prefix_count": int(ctx.cache_prefix_count),
            "ignore_cache_prefix": bool(ctx.ignore_cache_prefix),
            "keep_refetched_results": bool(ctx.keep_refetched_results),
            "artifact_reader_callable": reader_callable,
            "evidence_ledger_enabled": evidence_ledger_enabled,
            "dry_run": bool(ctx.dry_run),
        },
    )

    mutations = plan["mutations"]
    tokens_before: int | None = None
    if mutations and task is not None and not ctx.dry_run:
        try:
            from lib.tasks_pkg.compaction._tokens import _estimate_total_tokens

            tokens_before = _estimate_total_tokens(messages)
        except Exception as exc:
            logger.debug("[L1] pre-compaction token estimate unavailable: %s", exc)
            tokens_before = 0

    paired_assistant_indices: set[int] = ctx.scratch.setdefault(
        "paired_assistant_indices", set()
    )
    tool_tokens_saved = 0
    compacted_count = int(plan["compactedCount"])

    for m in mutations:
        idx = int(m["idx"])
        msg = messages[idx]
        orig_content = msg.get("content", "")
        new_content = m["newContent"]
        obs_packet = m.get("observationPacket")
        recompute_obs = False

        if m.get("needsDiskArchive"):
            archived = _disk_archive_placeholder(
                ctx, msg, orig_content, str(m["toolName"])
            )
            if archived:
                suffix = str(m.get("recoverySuffix") or "")
                new_content = archived + suffix
                recompute_obs = True

        msg["content"] = new_content
        if recompute_obs:
            paired_pos = m.get("pairedCallPos")
            if isinstance(paired_pos, list) and len(paired_pos) == 2:
                call = messages[int(paired_pos[0])]["tool_calls"][int(paired_pos[1])]
                retain_compacted_observation(msg, call, orig_content, task)
            base_len = int(m["baseTextLen"])
            extra_img = int(m["extraImageTokens"])
            tool_tokens_saved += max(0, base_len - len(msg["content"])) // 4 + extra_img
        else:
            if obs_packet is not None:
                msg[COMPACTED_OBSERVATION_FIELD] = obs_packet
            tool_tokens_saved += int(m["tokensSaved"])

        ctx.stamp(msg, int(m["beforeChars"]), len(msg["content"]))

    for pidx in plan["pairedAssistantIndices"]:
        paired_assistant_indices.add(int(pidx))

    if not int(plan["coldCount"]):
        logger.debug(
            "[L1] %d tool results fit count=%d/token=%d hot tail; "
            "skipping Phase B (Phase C image strip may still run)",
            int(plan["toolCount"]),
            _c.MICRO_HOT_TAIL,
            int(getattr(_c, "MICRO_HOT_TAIL_TOKENS", 48_000)),
        )

    _log_pass = logger.info if compacted_count and not ctx.dry_run else logger.debug
    _log_pass(
        "[L1] conv=%s  cold=%d  compacted=%d  "
        "skipped_short=%d  skipped_already=%d  ~%d tokens saved",
        _log_id(conv_id),
        int(plan["coldCount"]),
        compacted_count,
        int(plan["skippedShort"]),
        int(plan["skippedAlready"]),
        tool_tokens_saved,
    )
    if compacted_count and task is not None and not ctx.dry_run:
        try:
            from lib.context_telemetry import record_compaction_event
            from lib.tasks_pkg.compaction._tokens import _estimate_total_tokens

            record_compaction_event(
                task,
                trigger="l1",
                reason="cold_tool_results",
                tokens_before=int(tokens_before or 0),
                tokens_after=_estimate_total_tokens(messages),
            )
        except Exception as exc:
            logger.debug("[L1] context telemetry failed: %s", exc)
    return tool_tokens_saved
