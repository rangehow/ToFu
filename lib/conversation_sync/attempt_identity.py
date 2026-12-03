"""Identify executor tasks that belong to the conversation turn authority."""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib.conversation_sync import _rust_bridge as _rb

_ai = _rb.op("attempt_identity")
_text = lambda v: None if not v else str(v)


def is_conversation_attempt(context: Mapping[str, Any] | None) -> bool:
    if not isinstance(context, Mapping):
        return False
    turn_id, attempt_id = _text(context.get("_turnId")), _text(context.get("_attemptId"))
    inline, vu = bool(context.get("_inline_messages")), bool(context.get("_vu_subtask"))
    if _rb.native_ext is not None:
        return bool(_rb.native_ext.is_conversation_attempt(turn_id, attempt_id, inline, vu))
    return bool(_ai("is_conversation_attempt", turn_id=turn_id, attempt_id=attempt_id, inline_messages=inline, virtual_user_subtask=vu))


def persisted_result_is_conversation_attempt(metadata: Mapping[str, Any] | None) -> bool:
    if not isinstance(metadata, Mapping):
        return False
    turn_id, attempt_id = _text(metadata.get("turnId")), _text(metadata.get("attemptId"))
    if _rb.native_ext is not None:
        return bool(_rb.native_ext.persisted_result_is_conversation_attempt(turn_id, attempt_id))
    return bool(_ai("persisted_result_is_conversation_attempt", turn_id=turn_id, attempt_id=attempt_id))


__all__ = ["is_conversation_attempt", "persisted_result_is_conversation_attempt"]
