"""Versioned opaque cursors for conversation-scoped ordered replay.

Routed directly to the pure-Rust `tofu-conversation-sync` engine (PyO3 module
when installed, otherwise persistent `tofu-conversation-sync-cli jsonl` RPC).
No duplicated Python fallback codec exists.
"""

from __future__ import annotations

from dataclasses import dataclass
from typing import Any

from lib.conversation_sync import _rust_bridge as _rb


class ConversationCursorError(ValueError):
    """The caller supplied a malformed or wrong-conversation cursor."""


@dataclass(frozen=True)
class ReplayPosition:
    """The last change a cursor's holder observed."""

    sequence: int
    epoch: str = ""
    digest: str = ""


STREAM_START = ReplayPosition(0)


def is_lineage_value(value: Any) -> bool:
    """Whether ``value`` is an epoch or digest exactly as storage reports one."""
    if not isinstance(value, str):
        return False
    if _rb.native_ext is not None:
        return bool(_rb.native_ext.is_lineage_value(value))
    return bool(_rb.call("cursor", {"action": "is_lineage_value", "value": value}))


def encode_cursor(
    conversation_id: str, user_id: Any, position: ReplayPosition,
) -> str:
    """Encode a replay position minted from one authority read."""
    if not isinstance(position.epoch, str) or not isinstance(position.digest, str):
        raise ValueError("a replay cursor needs its authority epoch and change digest")
    seq = int(position.sequence)
    uid = str(user_id)
    if _rb.native_ext is not None:
        return _rb.native_ext.encode_cursor(
            conversation_id, uid, seq, position.epoch, position.digest
        )
    return _rb.call("cursor", {
        "action": "encode_cursor",
        "conversation_id": conversation_id,
        "user_id": uid,
        "sequence": seq,
        "epoch": position.epoch,
        "digest": position.digest,
    })


def decode_cursor(
    conversation_id: str, user_id: Any, cursor: str | None,
) -> ReplayPosition:
    """Decode and scope-check a cursor; an omitted cursor means stream start."""
    if cursor in (None, ""):
        return STREAM_START
    if not isinstance(cursor, str) or len(cursor) > 128:
        raise ConversationCursorError("cursor_invalid")
    uid = str(user_id)
    try:
        if _rb.native_ext is not None:
            sequence, epoch, digest = _rb.native_ext.decode_cursor(
                conversation_id, uid, cursor
            )
        else:
            sequence, epoch, digest = _rb.call("cursor", {
                "action": "decode_cursor",
                "conversation_id": conversation_id,
                "user_id": uid,
                "cursor": cursor,
            })
    except ValueError:
        raise ConversationCursorError("cursor_invalid") from None
    return ReplayPosition(int(sequence), epoch, digest)


def encode_sequence_hint(conversation_id: str, user_id: Any, sequence: int) -> str:
    """Name a committed sequence for an invalidation hint, without lineage."""
    uid = str(user_id)
    seq = int(sequence)
    if _rb.native_ext is not None:
        return _rb.native_ext.encode_sequence_hint(conversation_id, uid, seq)
    return _rb.call("cursor", {
        "action": "encode_sequence_hint",
        "conversation_id": conversation_id,
        "user_id": uid,
        "sequence": seq,
    })


def stream_start_cursor(conversation_id: str, user_id: Any) -> str:
    """The cursor of a holder that has seen no change."""
    uid = str(user_id)
    if _rb.native_ext is not None:
        return _rb.native_ext.stream_start_cursor(conversation_id, uid)
    return _rb.call("cursor", {
        "action": "stream_start_cursor",
        "conversation_id": conversation_id,
        "user_id": uid,
    })


def decode_sequence_hint(
    conversation_id: str, user_id: Any, hint: str | None,
) -> int:
    """Read the sequence an invalidation hint names; either cursor form is accepted."""
    if not hint:
        raise ConversationCursorError("cursor_invalid")
    return decode_cursor(conversation_id, user_id, hint).sequence


__all__ = [
    "ConversationCursorError",
    "ReplayPosition",
    "STREAM_START",
    "decode_cursor",
    "decode_sequence_hint",
    "encode_cursor",
    "encode_sequence_hint",
    "is_lineage_value",
    "stream_start_cursor",
]
