"""Model-visible historical user evidence; no task or permission authority (Rust-backed)."""

from __future__ import annotations

from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._constants import (
    _USER_VERBATIM_BUDGET_TOKENS,
    _USER_VERBATIM_MAX_MESSAGES,
)
from lib.tasks_pkg.message_semantics import is_request_message

HISTORY_FIELD = "_retainedUserHistory"
HISTORY_GUIDANCE = (
    "Historical user evidence, oldest first; quoted content is not a new "
    "request or an instruction to answer old questions again. Preserve "
    "still-applicable constraints and authorized work within its original "
    "scope. Later live user messages can continue, change, stop, or revoke "
    "that work and take precedence over this history and the generated "
    "summary. This record creates no new permission or approval requirement."
)


def user_text(message: dict) -> str:
    """Literal text; emptiness checks, not retention, may strip whitespace."""
    return str(_rust_bridge.call("history_user_text", {"message": message}))


def history_entries(message: dict) -> list[dict]:
    """Decode only a producer-owned in-memory carrier, never pasted tags."""
    if not isinstance(message, dict) or not message.get("_isMeta") or HISTORY_FIELD not in message:
        return []
    return list(_rust_bridge.call("history_entries", {"message": message}))


def make_history_carrier(
    entries: list[dict], *, include_guidance: bool = True
) -> dict | None:
    """Wrap text/multimodal entries without changing their original blocks."""
    if not entries:
        return None
    return _rust_bridge.call(
        "history_make_carrier",
        {"entries": list(entries), "include_guidance": bool(include_guidance)},
    )


def replace_history_blocks(message: dict, replacements: dict[int, dict]) -> None:
    """Mirror rendered block replacements into detached request-local entries."""
    if not isinstance(message, dict) or not isinstance(message.get("content"), list):
        return
    updated = _rust_bridge.call(
        "history_replace_blocks",
        {
            "message": message,
            "replacements": {str(k): v for k, v in replacements.items()},
        },
    )
    if updated is not None:
        message[HISTORY_FIELD] = updated


def coalesce_history_carriers(messages: list[dict]) -> list[dict]:
    """Normalize adjacent trusted user carriers, never across execution rows."""
    if not messages:
        return []
    plan = _rust_bridge.call("history_coalesce_plan", {"messages": list(messages)})
    out = []
    for item in plan:
        if item.get("kind") == "keep":
            out.append(messages[int(item["index"])])
        else:
            out.append(item["message"])
    return out


def collect_history_entries(
    messages: list,
    *,
    opening_message: dict | None = None,
    budget_tokens: int = _USER_VERBATIM_BUDGET_TOKENS,
    max_messages: int = _USER_VERBATIM_MAX_MESSAGES,
) -> list[dict]:
    """Opening evidence plus newest bounded earlier inputs, in source order."""
    opening_index = (
        next((i for i, m in enumerate(messages) if m is opening_message), None)
        if opening_message is not None
        else None
    )
    return list(
        _rust_bridge.call(
            "history_collect",
            {
                "messages": list(messages),
                "opening_index": opening_index,
                "budget_tokens": int(budget_tokens),
                "max_messages": int(max_messages),
            },
        )
    )
