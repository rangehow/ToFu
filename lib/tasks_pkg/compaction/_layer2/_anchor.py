"""Layer 2 — boundary / anchor / extraction helpers (Rust-backed)."""

from __future__ import annotations

import math

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._constants import (
    _INTRA_TURN_HOT_ROUNDS,
    _MAX_PRESERVE_TURNS,
    _PERSIST_DIR_BASE,
    _USER_VERBATIM_BUDGET_TOKENS,
    _USER_VERBATIM_MAX_MESSAGES,
)
from lib.tasks_pkg.compaction._history import user_text

logger = get_logger(__name__)


def _objective_anchor_index(messages: list) -> int | None:
    """Index of the OPENING-REQUEST ANCHOR — the first real user message."""
    res = _rust_bridge.call("anchor_objective_index", {"messages": list(messages)})
    return int(res) if res is not None else None


def _extract_current_query(messages: list) -> str:
    """Extract the most recent real/current user query from messages."""
    return str(_rust_bridge.call("anchor_current_query", {"messages": list(messages)}))


def _user_message_text(msg: dict) -> str:
    """Plain-text content of a user message ('' when it carries no text)."""
    return user_text(msg)


def _extract_objective_anchor_text(messages: list) -> str:
    """Literal opening-request evidence for summary dispatch and projection."""
    return str(
        _rust_bridge.call("anchor_objective_text", {"messages": list(messages)})
    )


def _collect_user_verbatim(
    old_messages: list,
    *,
    budget_tokens: int = _USER_VERBATIM_BUDGET_TOKENS,
    max_messages: int = _USER_VERBATIM_MAX_MESSAGES,
) -> list[str]:
    """Select real user-message texts from the to-be-summarized OLD region."""
    return list(
        _rust_bridge.call(
            "anchor_collect_user_verbatim",
            {
                "old_messages": list(old_messages),
                "budget_tokens": int(budget_tokens),
                "max_messages": int(max_messages),
            },
        )
    )


def _find_turn_boundary(
    messages: list,
    *,
    budget_tokens: float = float("inf"),
    max_turns: int = _MAX_PRESERVE_TURNS,
) -> int:
    """Find the preservation boundary using the turn abstraction."""
    finite_budget = (
        float(budget_tokens)
        if isinstance(budget_tokens, (int, float)) and math.isfinite(budget_tokens)
        else None
    )
    return int(
        _rust_bridge.call(
            "anchor_find_turn_boundary",
            {
                "messages": list(messages),
                "budget_tokens": finite_budget,
                "max_turns": int(max_turns),
            },
        )
    )


def _split_cold_rounds(
    rounds: list,
    hot_rounds: int = _INTRA_TURN_HOT_ROUNDS,
    *,
    hot_budget_tokens: int | None = None,
    base_tokens: int = 0,
    token_cost=None,
):
    """Split a round sequence into ``(cold, hot)`` at the intra-turn fold line."""
    hr = max(1, int(hot_rounds))
    n = len(rounds)
    if hot_budget_tokens is None:
        res = _rust_bridge.call(
            "anchor_split_cold_counts",
            {"round_count": n, "hot_rounds": hr},
        )
        cold_n = int(res["coldCount"])
        return list(rounds[:cold_n]), list(rounds[cold_n:])

    if n == 0:
        return [], []
    if not callable(token_cost):
        raise TypeError("token_cost must be callable with hot_budget_tokens")
    tail_start = max(0, n - hr)
    # Evaluate token_cost in reverse over the hot window (newest -> oldest).
    rev_costs = [max(0, int(token_cost(r))) for r in reversed(rounds[tail_start:])]
    costs = [0] * tail_start + list(reversed(rev_costs))
    res = _rust_bridge.call(
        "anchor_split_cold_counts",
        {
            "round_count": n,
            "hot_rounds": hr,
            "hot_budget_tokens": int(hot_budget_tokens),
            "base_tokens": int(base_tokens),
            "round_costs": costs,
        },
    )
    cold_n = int(res["coldCount"])
    return list(rounds[:cold_n]), list(rounds[cold_n:])


def _apiform_tool_rounds(messages: list) -> list:
    """Group api-form message indices into tool-call ROUNDS."""
    spans = _rust_bridge.call(
        "anchor_apiform_tool_rounds", {"messages": list(messages)}
    )
    return [(int(s), int(e)) for s, e in spans]


def _fold_recent_intra_turn(
    recent_messages: list,
    hot_rounds: int = _INTRA_TURN_HOT_ROUNDS,
    hot_budget_tokens: int | None = None,
):
    """Fold COLD tool-call rounds out of an api-form PRESERVED region."""
    res = _rust_bridge.call(
        "anchor_fold_recent_intra_turn",
        {
            "recent_messages": list(recent_messages),
            "hot_rounds": int(hot_rounds),
            "hot_budget_tokens": (
                int(hot_budget_tokens) if hot_budget_tokens is not None else None
            ),
        },
    )
    kept = [recent_messages[int(i)] for i in res["keptIndices"]]
    cold = [recent_messages[int(i)] for i in res["coldIndices"]]
    return kept, cold


def _plan_cross_turn_tail(messages, *, budget_tokens, max_turns):
    """Select global complete execution rounds before the whole-turn cut."""
    res = _rust_bridge.call(
        "anchor_plan_cross_turn_tail",
        {
            "messages": list(messages),
            "budget_tokens": int(budget_tokens),
            "max_turns": int(max_turns),
        },
    )
    boundary = int(res["boundary"])
    recent = [messages[int(i)] for i in res["recentIndices"]]
    cold = [messages[int(i)] for i in res["coldIndices"]]
    return boundary, recent, cold


def _coerce_spec_list(value) -> list:
    """Coerce a tool arg that should be a list-of-specs into a real list."""
    if isinstance(value, list):
        return value
    return list(_rust_bridge.call("anchor_coerce_spec_list", {"value": value}))


def _normalise_recent_file_path(value) -> str:
    """Return one stable model-visible path or ``''`` for transport artifacts."""
    if not isinstance(value, str):
        return ""
    return str(
        _rust_bridge.call(
            "anchor_normalise_recent_path",
            {"value": value, "persist_dir_base": str(_PERSIST_DIR_BASE)},
        )
    )


def _successful_file_tool_call_objects(messages: list) -> set[int]:
    """Return object identities of calls with adjacent successful results."""
    pos = _rust_bridge.call(
        "anchor_successful_file_calls", {"messages": list(messages)}
    )
    out: set[int] = set()
    for ai, ci in pos:
        msg = messages[int(ai)]
        calls = msg.get("tool_calls") if isinstance(msg, dict) else None
        if isinstance(calls, list) and 0 <= int(ci) < len(calls):
            out.add(id(calls[int(ci)]))
    return out


def _extract_recently_accessed_files(messages: list, max_files: int = 8) -> list[str]:
    """Scan newest-first for successful, durable read/write file paths."""
    return list(
        _rust_bridge.call(
            "anchor_extract_recent_files",
            {
                "messages": list(messages),
                "max_files": int(max_files or 0),
                "persist_dir_base": str(_PERSIST_DIR_BASE),
            },
        )
    )
