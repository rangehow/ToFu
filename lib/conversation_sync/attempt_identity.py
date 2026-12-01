"""Identify executor tasks that belong to the conversation turn authority.

Routed directly to the pure-Rust `tofu-conversation-sync` engine.
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib.conversation_sync import _rust_bridge as _rb


def _text(value: Any) -> str | None:
    return None if not value else str(value)


def is_conversation_attempt(context: Mapping[str, Any] | None) -> bool:
    """Return whether *context* owns a complete turn/attempt identity."""
    if not isinstance(context, Mapping):
        return False
    turn_id = _text(context.get("_turnId"))
    attempt_id = _text(context.get("_attemptId"))
    inline_messages = bool(context.get("_inline_messages"))
    vu_subtask = bool(context.get("_vu_subtask"))
    if _rb.native_ext is not None:
        return bool(_rb.native_ext.is_conversation_attempt(
            turn_id, attempt_id, inline_messages, vu_subtask
        ))
    return bool(_rb.call("attempt_identity", {
        "action": "is_conversation_attempt",
        "turn_id": turn_id,
        "attempt_id": attempt_id,
        "inline_messages": inline_messages,
        "virtual_user_subtask": vu_subtask,
    }))


def persisted_result_is_conversation_attempt(
    metadata: Mapping[str, Any] | None,
) -> bool:
    """Recognize persisted executor rows without a redundant mode marker."""
    if not isinstance(metadata, Mapping):
        return False
    turn_id = _text(metadata.get("turnId"))
    attempt_id = _text(metadata.get("attemptId"))
    if _rb.native_ext is not None:
        return bool(_rb.native_ext.persisted_result_is_conversation_attempt(
            turn_id, attempt_id
        ))
    return bool(_rb.call("attempt_identity", {
        "action": "persisted_result_is_conversation_attempt",
        "turn_id": turn_id,
        "attempt_id": attempt_id,
    }))


__all__ = [
    "is_conversation_attempt",
    "persisted_result_is_conversation_attempt",
]
