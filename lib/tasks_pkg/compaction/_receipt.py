"""Build the bounded, machine-readable result attached to a compaction archive (Rust-backed)."""

from __future__ import annotations

from collections.abc import Iterable, Mapping

from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._summary_failure import (
    validate_summary_attempts,
    validate_summary_failure,
)

COMPACTION_RECEIPT_SCHEMA_VERSION = "tofu.compaction-receipt/v1"
MAX_RECEIPT_RECENT_FILES = 8


def _count(value) -> int:
    try:
        return max(0, int(value or 0))
    except (TypeError, ValueError, OverflowError):
        return 0


def summary_usage_details(usage: Mapping | None) -> dict:
    """Normalize provider-specific summary usage into one finite contract."""
    from lib.cost import normalize_usage, split_input_tokens

    raw = dict(usage) if isinstance(usage, Mapping) else {}
    normalized = normalize_usage(raw)
    _uncached, input_tokens = split_input_tokens(raw)
    output_tokens = _count(normalized.get("output"))
    return {
        "inputTokens": _count(input_tokens),
        "outputTokens": output_tokens,
        "totalTokens": _count(input_tokens) + output_tokens,
        "cacheReadTokens": _count(normalized.get("cache_read")),
        "cacheWriteTokens": _count(normalized.get("cache_write")),
    }


def _economics_details(economics: Mapping | None) -> dict:
    if not isinstance(economics, Mapping):
        return {}
    from lib.cost import normalize_usage

    econ_dict = dict(economics)
    normalized_usage = normalize_usage(econ_dict)
    return _rust_bridge.call(
        "receipt_economics",
        {
            "economics": econ_dict,
            "normalized_cache_read": _count(normalized_usage.get("cache_read")),
        },
    )


def _summary_selection_details(value) -> dict:
    """Keep only valid, bounded selection evidence; never invent an AA score."""
    if not isinstance(value, Mapping):
        return {}
    return _rust_bridge.call("receipt_selection_details", {"value": dict(value)})


def _recent_files(values: Iterable | None) -> list[str]:
    return list(
        _rust_bridge.call("receipt_recent_files", {"values": list(values or ())})
    )


def _sanitize_summary_usage_for_receipt(summary_usage: Mapping | None) -> dict | None:
    if not isinstance(summary_usage, Mapping):
        return None
    out: dict = {}
    if "_summaryAttempts" in summary_usage:
        out["_summaryAttempts"] = validate_summary_attempts(
            summary_usage.get("_summaryAttempts")
        )
    if "_summaryFailure" in summary_usage:
        out["_summaryFailure"] = validate_summary_failure(
            summary_usage.get("_summaryFailure")
        )
    if "_summaryRoute" in summary_usage:
        route = summary_usage.get("_summaryRoute")
        if route is None or route == {}:
            out["_summaryRoute"] = {}
        elif isinstance(route, Mapping):
            r = {}
            for k in ("modelId", "providerId", "policy", "reason", "costBasis"):
                v = route.get(k)
                if v is not None:
                    r[k] = str(v)
            if "selectionBasis" in route:
                sel = route["selectionBasis"]
                r["selectionBasis"] = dict(sel) if isinstance(sel, Mapping) else None
            out["_summaryRoute"] = r
        else:
            out["_summaryRoute"] = False  # non-mapping ignored by receipt builder
    return out


def build_compaction_receipt(
    *,
    trigger: str,
    status: str,
    strategy: str,
    implementation: str,
    mode: str = "",
    continuation_format: str = "none",
    continuation_phase: str = "",
    continuity_digest: str = "",
    summary_generated: bool = False,
    summary_text: str = "",
    summary_usage: Mapping | None = None,
    summary_duration_ms: int | float = 0,
    projected_summary_usage_tokens: int = 0,
    summary_rejected: bool = False,
    summary_rejection_reason: str = "",
    summarized_messages: int = 0,
    preserved_turns: int = 0,
    folded_tool_rounds: int = 0,
    objective_anchored: bool = False,
    durable_objective_applied: bool = False,
    retained_user_messages: int = 0,
    recent_files: Iterable | None = None,
    turn_diff_included: bool = False,
    economics: Mapping | None = None,
    evidence_retained: Iterable | None = None,
    evidence_lost: Iterable | None = None,
    reconcile_attempts: int = 0,
    stripped_images: int = 0,
    truncated_chars: int = 0,
    dropped_messages: int = 0,
    wire_bytes_before: int = 0,
    wire_bytes_after: int = 0,
    outcome_reason: str = "",
    context_budget: Mapping | None = None,
) -> dict:
    """Return one bounded receipt shared by automatic/manual/recovery paths."""
    from lib.cost import normalize_usage
    from lib.tasks_pkg.compaction._summary_cost import summary_cost_details

    usage = summary_usage_details(summary_usage)
    cost = summary_cost_details(summary_usage)
    econ_dict = dict(economics) if isinstance(economics, Mapping) else None
    norm_cache_read = (
        _count(normalize_usage(econ_dict).get("cache_read"))
        if econ_dict is not None
        else 0
    )
    return _rust_bridge.call(
        "receipt_build",
        {
            "trigger": trigger,
            "status": status,
            "strategy": strategy,
            "implementation": implementation,
            "mode": mode,
            "continuation_format": continuation_format,
            "continuation_phase": continuation_phase,
            "continuity_digest": continuity_digest,
            "summary_generated": bool(summary_generated),
            "summary_text": str(summary_text or ""),
            "summary_usage": _sanitize_summary_usage_for_receipt(summary_usage),
            "usage_details": usage,
            "cost_details": cost,
            "summary_duration_ms": summary_duration_ms,
            "projected_summary_usage_tokens": projected_summary_usage_tokens,
            "summary_rejected": bool(summary_rejected),
            "summary_rejection_reason": summary_rejection_reason,
            "summarized_messages": summarized_messages,
            "preserved_turns": preserved_turns,
            "folded_tool_rounds": folded_tool_rounds,
            "objective_anchored": bool(objective_anchored),
            "durable_objective_applied": bool(durable_objective_applied),
            "retained_user_messages": retained_user_messages,
            "recent_files": list(recent_files or ()),
            "turn_diff_included": bool(turn_diff_included),
            "economics": econ_dict,
            "economics_normalized_cache_read": norm_cache_read,
            "evidence_retained_count": len(list(evidence_retained or ())),
            "evidence_lost_count": len(list(evidence_lost or ())),
            "reconcile_attempts": reconcile_attempts,
            "stripped_images": stripped_images,
            "truncated_chars": truncated_chars,
            "dropped_messages": dropped_messages,
            "wire_bytes_before": wire_bytes_before,
            "wire_bytes_after": wire_bytes_after,
            "outcome_reason": outcome_reason,
            "context_budget": dict(context_budget) if isinstance(context_budget, Mapping) else None,
        },
    )


def pending_compaction_receipt(trigger: str) -> dict:
    """Receipt written with the pre-compaction snapshot before work settles."""
    return build_compaction_receipt(
        trigger=trigger,
        status="pending",
        strategy="pending",
        implementation="pending",
    )


__all__ = [
    "COMPACTION_RECEIPT_SCHEMA_VERSION",
    "MAX_RECEIPT_RECENT_FILES",
    "build_compaction_receipt",
    "pending_compaction_receipt",
    "summary_usage_details",
]
