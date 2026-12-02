"""Token estimation + context-limit decision helpers (Rust-backed)."""

from __future__ import annotations

from contextlib import nullcontext
import time

from lib.conversation_sync.settled_rows import SettledDict, memo_get, memo_put
from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._constants import (
    _AUTO_COMPACT_MIN_PAYBACK_ROUNDS,
    _COMPACTION_RESERVE,
    _COORDINATOR_WORKING_SET_TOKENS,
    _DEFAULT_CONTEXT_LIMIT,
    _IMAGE_TOKENS_DEFAULT,
    _IMAGE_TOKENS_LOW,
    _OUTPUT_RESERVE,
    _SUMMARY_COOLDOWN,
    _SUMMARY_TRIGGER_RATIO,
    _cooldown_lock,
    _summary_cooldowns,
)

logger = get_logger(__name__)

_TASK_TOOL_SCHEMA = object()
_SETTLED_MESSAGE_ESTIMATE_KEY = ("compaction.message-estimate",)

_COMPACTION_CADENCE_MAX_GAPS = 8
_COMPACTION_CADENCE_MAX_PAYBACK_ROUNDS = 6.0
_AUDIO_TOKENS_PER_SECOND = 10.0
_AUDIO_TOKEN_CACHE_SIZE = 32
_CLAUDE_IMAGE_MAX_EDGE_PX = 1568
_CLAUDE_IMAGE_MAX_PIXELS = 1_150_000
_CLAUDE_IMAGE_PIXELS_PER_TOKEN = 750
_MIN_USABLE_RATIO = 0.7


def _image_block_tokens(block: dict) -> int:
    """Per-image estimate honoring the OpenAI ``detail`` field when set."""
    return int(_rust_bridge.call("tokens_image_block", {"block": block}))


def _data_url_image_size(url) -> tuple[int, int] | None:
    """Read ``(width, height)`` from a base64 image data URL's header."""
    if not isinstance(url, str) or not url.startswith("data:"):
        return None
    res = _rust_bridge.call("tokens_data_url_image_size", {"url": url})
    return (int(res[0]), int(res[1])) if res else None


def claude_image_tokens(block: dict, model: str) -> int | None:
    """Tokens Claude bills for one ``image_url`` block, from its pixel size."""
    if not model:
        return None
    from lib.model_info import is_claude

    if not is_claude(model):
        return None
    res = _rust_bridge.call(
        "tokens_claude_image", {"block": block, "is_claude": True}
    )
    return int(res) if res is not None else None


def _estimate_message_tokens(msg: dict) -> int:
    return int(_rust_bridge.call("tokens_estimate_msg", {"message": msg}))


def _estimate_msg_tokens(msg: dict) -> int:
    """Rough token estimate for a single message (CJK-aware, memoized on SettledDict)."""
    if type(msg) is SettledDict:
        estimate = memo_get(msg, _SETTLED_MESSAGE_ESTIMATE_KEY)
        if estimate is None:
            estimate = memo_put(
                msg, _SETTLED_MESSAGE_ESTIMATE_KEY, _estimate_message_tokens(msg)
            )
        return estimate
    return _estimate_message_tokens(msg)


def _estimate_total_tokens(messages: list) -> int:
    """Sum per-message CJK-aware estimates in batched Rust calls."""
    if not messages:
        return 0
    total = 0
    uncached: list = []
    for m in messages:
        if type(m) is SettledDict:
            cached = memo_get(m, _SETTLED_MESSAGE_ESTIMATE_KEY)
            if cached is not None:
                total += cached
                continue
            val = _estimate_message_tokens(m)
            memo_put(m, _SETTLED_MESSAGE_ESTIMATE_KEY, val)
            total += val
        else:
            uncached.append(m)
    if uncached:
        total += int(
            _rust_bridge.call("tokens_estimate_total", {"messages": uncached})
        )
    return total


def estimate_msg_tokens_for_model(msg: dict, model: str = "") -> int:
    """``_estimate_msg_tokens`` with Claude images priced by pixel size."""
    is_claude_model = False
    if model:
        from lib.model_info import is_claude

        is_claude_model = bool(is_claude(model))
    if not is_claude_model:
        return _estimate_msg_tokens(msg)
    return int(
        _rust_bridge.call(
            "tokens_estimate_msg_for_model",
            {"message": msg, "is_claude": True},
        )
    )


def _fallback_tool_schema_tokens(tools, *, model: str) -> int:
    """Keep the full-request contract when the canonical counter degrades."""
    if not tools:
        return 0
    try:
        from lib.context_telemetry import tool_schema_tokens

        return max(0, int(tool_schema_tokens(tools, model=model) or 0))
    except Exception as exc:
        logger.warning(
            "[Compact] tool-schema fallback failed; request estimate may be incomplete: %s",
            exc,
        )
        return 0


def _task_text_count_memo(task: dict | None):
    if task is None:
        return None
    memo = task.get("_requestTextCountMemo")
    if memo is None:
        from lib.token_counter import RequestTextCounts

        memo = task.setdefault("_requestTextCountMemo", RequestTextCounts())
    return memo


def task_round_text_identities(task: dict | None):
    memo = _task_text_count_memo(task)
    return memo.shared_text_identities() if memo is not None else nullcontext()


def _task_text_count_view(task: dict | None, tool_schema):
    memo = _task_text_count_memo(task)
    if memo is None:
        return None
    return memo.view(
        "request" if tool_schema is _TASK_TOOL_SCHEMA else "admission",
        reuse_tool_schema_identity=True,
    )


def serving_model(task: dict | None) -> str:
    """The logical model the task's next request is sent to."""
    from lib.llm_dispatch.native_context_scope import native_task_context_profile

    routed = native_task_context_profile(task or {})
    if routed and routed.get("model"):
        return str(routed["model"])
    task = task or {}
    return str(task.get("model") or (task.get("config") or {}).get("model") or "")


def _count_tokens_authoritative(
    messages: list,
    task: dict | None = None,
    *,
    measurement_out: dict | None = None,
    tool_schema=_TASK_TOOL_SCHEMA,
    collect_reusable_text_counts: bool = False,
) -> tuple[int, str]:
    """The complete request size in the serving model's units."""
    view = _task_text_count_view(task, tool_schema)
    with view.estimating() if view is not None else nullcontext():
        return _count_tokens_in_view(
            messages,
            task,
            measurement_out=measurement_out,
            tool_schema=tool_schema,
            collect_reusable_text_counts=collect_reusable_text_counts,
            text_count_view=view,
        )


def _count_tokens_in_view(
    messages: list,
    task: dict | None,
    *,
    measurement_out: dict | None,
    tool_schema,
    collect_reusable_text_counts: bool,
    text_count_view,
) -> tuple[int, str]:
    model = serving_model(task)
    from lib.tasks_pkg.compaction._ownership import compaction_owner_key

    owner_key = compaction_owner_key(task)
    tools = (
        (task or {}).get("_tool_schema") or None
        if tool_schema is _TASK_TOOL_SCHEMA
        else tool_schema or None
    )

    local: int | None = None
    ledger = None
    method = "heuristic_fallback"
    try:
        from lib.token_counter import count_tokens

        result = count_tokens(
            messages,
            model=model,
            tools=tools,
            mode="tiktoken",
            measurement_out=(
                measurement_out
                if (collect_reusable_text_counts and isinstance(measurement_out, dict))
                else None
            ),
            text_count_memo=text_count_view,
        )
        local = int(result.get("tokens", 0))
        method = str(result.get("method", "unknown"))
        if method == "tiktoken" and text_count_view is not None:
            from lib.token_counter.tiktoken_counter import request_ledger

            ledger = request_ledger(messages, tools, model=model, view=text_count_view)
    except Exception as e:
        logger.warning(
            "[Compact] local token count failed, falling back to the heuristic estimate: %s",
            e,
        )
    if local is None:
        local = _estimate_total_tokens(messages) + _fallback_tool_schema_tokens(
            tools, model=model
        )
        method = "heuristic_fallback"

    from lib.token_counter.serving_units import measure_request
    from lib.token_counter.tiktoken_counter import encoding_for_model

    measured = measure_request(
        model=model,
        local_tokens=local,
        ledger=ledger,
        owner_key=owner_key,
        local_encoding=encoding_for_model(model) if method == "tiktoken" else None,
    )
    tokens = measured.tokens
    if isinstance(measurement_out, dict):
        if ledger is not None:
            tools_local = ledger.tool_tokens
        elif method == "tiktoken":
            from lib.token_counter import count_text
            from lib.token_counter.base import iter_message_texts

            tools_local = sum(
                count_text(text, model=model, reusable=True)
                for text in iter_message_texts(None, None, tools)
            )
        else:
            tools_local = _fallback_tool_schema_tokens(tools, model=model)
        message_local = max(0, local - tools_local)
    method = f"{method}+{measured.source}"
    if isinstance(measurement_out, dict):
        measurement_out.update(
            {
                "message_tokens": (tokens * message_local // local) if local else 0,
                "message_count": len(messages),
                "gate_tokens": int(tokens),
                "local_tokens": int(local),
                "method": method,
                "token_units": measured.evidence(),
                "serving_measurement": measured,
            }
        )
    return tokens, method


def _parse_reported_token_count(error_text: str) -> int | None:
    requested, _stated_max = _parse_context_overflow(error_text)
    return requested


def _parse_context_overflow(error_text: str) -> tuple[int | None, int | None]:
    if not error_text or not isinstance(error_text, str):
        return None, None
    res = _rust_bridge.call("tokens_parse_overflow", {"error_text": error_text})
    return res.get("requested"), res.get("statedMax")


def _human_size(byte_count: int) -> str:
    return str(_rust_bridge.call("tokens_human_size", {"byte_count": int(byte_count)}))


def _get_static_context_limit(task: dict | None = None) -> int:
    model = ((task or {}).get("config", {}) or {}).get("model", "") or ""
    try:
        from lib.model_info import context_profile

        window = context_profile(
            model, (task or {}).get("provider_id") or ""
        ).get("window")
        if window is not None:
            return int(window)
    except Exception as e:
        logger.debug("[Compact] model context profile failed: %s", e)
    return _DEFAULT_CONTEXT_LIMIT


def _usable_context(context_limit: int) -> int:
    return int(
        _rust_bridge.call(
            "tokens_usable_context",
            {
                "context_limit": int(context_limit),
                "output_reserve": int(_OUTPUT_RESERVE),
                "compaction_reserve": int(_COMPACTION_RESERVE),
            },
        )
    )


def _get_context_limit(task: dict | None = None) -> int:
    from lib.llm_dispatch.context_policy import task_context_profile

    routed = task_context_profile(task)
    if routed is not None:
        return int(routed["window"])
    static_limit = _get_static_context_limit(task)
    if not task:
        return static_limit
    try:
        from lib.context_limits import resolve_learned_context_limit

        provider_id = task.get("provider_id") or ""
        model = (task.get("config", {}) or {}).get("model", "") or ""
        return resolve_learned_context_limit(provider_id, model, static_limit)
    except Exception as e:
        logger.debug("[Compact] context_limits lookup failed: %s", e)
    return static_limit


def resolve_model_context_profile(model: str, provider_id: str = "") -> dict:
    from lib.llm_dispatch.context_policy import pinned_context_profile
    from lib.model_info import resolved_context_profile

    routed = pinned_context_profile(model, provider_id=provider_id)
    return routed or resolved_context_profile(model or "", provider_id or "")


def resolve_model_context_limit(model: str, provider_id: str = "") -> int:
    profile = resolve_model_context_profile(model, provider_id)
    return (
        int(profile["window"])
        if profile["window"] is not None
        else _DEFAULT_CONTEXT_LIMIT
    )


def build_context_policy() -> dict:
    return _rust_bridge.call(
        "tokens_build_policy",
        {
            "default_limit": int(_DEFAULT_CONTEXT_LIMIT),
            "output_reserve": int(_OUTPUT_RESERVE),
            "compaction_reserve": int(_COMPACTION_RESERVE),
            "summary_trigger_ratio": float(_SUMMARY_TRIGGER_RATIO),
        },
    )


def _record_compaction_cadence(
    task: dict | None, current_round: object = None
) -> int | None:
    if not isinstance(task, dict):
        return None
    res = _rust_bridge.call(
        "tokens_cadence_update",
        {
            "previous_last_round": task.get("_compactionCadenceLastRound"),
            "existing_gaps": task.get("_compactionCadenceRoundGaps"),
            "current_round": current_round,
        },
    )
    if not res or not res.get("valid"):
        return None
    if res.get("newGaps") is not None:
        task["_compactionCadenceRoundGaps"] = list(res["newGaps"])
    if res.get("newLastRound") is not None:
        task["_compactionCadenceLastRound"] = int(res["newLastRound"])
    return res.get("gap")


def _observed_compaction_cadence_payback_horizon(
    task: dict | None,
    current_round: object = None,
    *,
    remaining_api_rounds: object = None,
) -> float:
    return float(
        _rust_bridge.call(
            "tokens_cadence_horizon",
            {
                "raw_gaps": (
                    task.get("_compactionCadenceRoundGaps")
                    if isinstance(task, dict)
                    else None
                ),
                "previous_last_round": (
                    task.get("_compactionCadenceLastRound")
                    if isinstance(task, dict)
                    else None
                ),
                "current_round": current_round,
                "remaining_api_rounds": remaining_api_rounds,
                "min_payback_rounds": float(_AUTO_COMPACT_MIN_PAYBACK_ROUNDS),
            },
        )
    )


def _coordinator_working_set(task: dict | None) -> int:
    from lib.tasks_pkg.coordinator_policy import is_dispatch_only_coordinator

    return _COORDINATOR_WORKING_SET_TOKENS if is_dispatch_only_coordinator(task) else 0


def _pricing_tier_compaction_ceiling(
    task: dict | None, *, model: str | None = None, provider_id: str | None = None
) -> int:
    task = task if isinstance(task, dict) else {}
    config = task.get("config")
    config = config if isinstance(config, dict) else {}
    model = str(model or task.get("model") or config.get("model") or "").strip()
    if not model:
        return 0
    provider_id = (
        provider_id
        or task.get("provider_id")
        or config.get("provider_id")
        or config.get("providerId")
        or None
    )
    try:
        from lib.pricing import first_pricing_increase_boundary

        boundary = first_pricing_increase_boundary(model, provider_id)
    except Exception:
        return 0
    if not isinstance(boundary, dict):
        return 0
    limit = int(boundary.get("maxPromptTokens") or 0)
    from lib.tasks_pkg.compaction._constants import MICRO_HOT_TAIL_TOKENS

    return limit if limit > MICRO_HOT_TAIL_TOKENS else 0


def _compaction_trigger_threshold(
    task: dict | None = None, *, context_limit: int | None = None
) -> tuple[int, int, int]:
    """Return ``(effective, window_safety, economic_working_set)`` thresholds."""
    if context_limit is None:
        context_limit = _get_context_limit(task)
    res = _rust_bridge.call(
        "tokens_trigger_threshold",
        {
            "context_limit": int(context_limit),
            "output_reserve": int(_OUTPUT_RESERVE),
            "compaction_reserve": int(_COMPACTION_RESERVE),
            "summary_trigger_ratio": float(_SUMMARY_TRIGGER_RATIO),
            "coordinator_working_set": int(_coordinator_working_set(task)),
            "pricing_tier_ceiling": int(_pricing_tier_compaction_ceiling(task)),
        },
    )
    return int(res["effective"]), int(res["windowSafety"]), int(res["workingSet"])


def _should_force_compact(
    messages: list,
    task: dict | None = None,
    *,
    measurement_out: dict | None = None,
    current_round: object = None,
    remaining_api_rounds: object = None,
) -> bool:
    """Decide whether force-compact should fire."""
    from lib.tasks_pkg.compaction._ownership import compaction_owner_key

    conv_id = compaction_owner_key(task)
    log_id = conv_id if conv_id else "?"

    with _cooldown_lock:
        last = _summary_cooldowns.get(conv_id, 0)
        elapsed = time.time() - last
        if elapsed < _SUMMARY_COOLDOWN:
            logger.debug(
                "[Compact] conv=%s  cooldown active (%.0fs remaining)",
                log_id,
                _SUMMARY_COOLDOWN - elapsed,
            )
            return False

    context_limit = _get_context_limit(task)
    usable = _usable_context(context_limit)
    trigger_threshold, window_threshold, working_set = _compaction_trigger_threshold(
        task, context_limit=context_limit
    )
    total_tokens, method = _count_tokens_authoritative(
        messages, task, measurement_out=measurement_out
    )
    if total_tokens > trigger_threshold:
        logger.info(
            "[Compact] Force-compact TRIGGERED  conv=%s  tokens=%d (via %s) > threshold=%d  "
            "(limit=%d, usable=%d, window_threshold=%d, working_set=%d, ratio=%.0f%%)",
            log_id,
            total_tokens,
            method,
            trigger_threshold,
            context_limit,
            usable,
            window_threshold,
            working_set,
            _SUMMARY_TRIGGER_RATIO * 100,
        )
        return True
    return False
