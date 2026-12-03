"""Versioned opaque cursors backed by Rust `tofu-conversation-sync`."""

from __future__ import annotations

from dataclasses import dataclass
from typing import Any

from lib.conversation_sync import _rust_bridge as _rb

_cur = _rb.op("cursor")


class ConversationCursorError(ValueError):
    """Malformed or wrong-conversation cursor."""


@dataclass(frozen=True)
class ReplayPosition:
    sequence: int
    epoch: str = ""
    digest: str = ""


STREAM_START = ReplayPosition(0)


def is_lineage_value(value: Any) -> bool:
    if not isinstance(value, str):
        return False
    return bool(_rb.native_ext.is_lineage_value(value)) if _rb.native_ext is not None else bool(_cur("is_lineage_value", value=value))


def encode_cursor(conversation_id: str, user_id: Any, position: ReplayPosition) -> str:
    if not isinstance(position.epoch, str) or not isinstance(position.digest, str):
        raise ValueError("a replay cursor needs its authority epoch and change digest")
    seq, uid = int(position.sequence), str(user_id)
    if _rb.native_ext is not None:
        return _rb.native_ext.encode_cursor(conversation_id, uid, seq, position.epoch, position.digest)
    return _cur("encode_cursor", conversation_id=conversation_id, user_id=uid, sequence=seq, epoch=position.epoch, digest=position.digest)


def decode_cursor(conversation_id: str, user_id: Any, cursor: str | None) -> ReplayPosition:
    if cursor in (None, ""):
        return STREAM_START
    if not isinstance(cursor, str) or len(cursor) > 128:
        raise ConversationCursorError("cursor_invalid")
    uid = str(user_id)
    try:
        seq, epoch, digest = (
            _rb.native_ext.decode_cursor(conversation_id, uid, cursor)
            if _rb.native_ext is not None
            else _cur("decode_cursor", conversation_id=conversation_id, user_id=uid, cursor=cursor)
        )
    except ValueError:
        raise ConversationCursorError("cursor_invalid") from None
    return ReplayPosition(int(seq), epoch, digest)


def encode_sequence_hint(conversation_id: str, user_id: Any, sequence: int) -> str:
    uid, seq = str(user_id), int(sequence)
    return _rb.native_ext.encode_sequence_hint(conversation_id, uid, seq) if _rb.native_ext is not None else _cur("encode_sequence_hint", conversation_id=conversation_id, user_id=uid, sequence=seq)


def stream_start_cursor(conversation_id: str, user_id: Any) -> str:
    uid = str(user_id)
    return _rb.native_ext.stream_start_cursor(conversation_id, uid) if _rb.native_ext is not None else _cur("stream_start_cursor", conversation_id=conversation_id, user_id=uid)


def decode_sequence_hint(conversation_id: str, user_id: Any, hint: str | None) -> int:
    if not hint:
        raise ConversationCursorError("cursor_invalid")
    return decode_cursor(conversation_id, user_id, hint).sequence


__all__ = [
    "ConversationCursorError", "ReplayPosition", "STREAM_START", "decode_cursor",
    "decode_sequence_hint", "encode_cursor", "encode_sequence_hint", "is_lineage_value", "stream_start_cursor",
]
