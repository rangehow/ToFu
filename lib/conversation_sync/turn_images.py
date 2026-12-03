"""Application-boundary decoding for lazy historical Turn images."""

from __future__ import annotations

import base64
from dataclasses import dataclass
from typing import Any

from lib.conversation_sync import _rust_bridge as _rb
from lib.storage.errors import StorageError

_ti = _rb.op("turn_image")


class ConversationTurnImageNotFound(LookupError):
    pass


class ConversationTurnImageStale(RuntimeError):
    def __init__(self, current_projection_revision: int) -> None:
        super().__init__("Conversation Turn image revision is stale")
        self.current_projection_revision = current_projection_revision


@dataclass(frozen=True, slots=True)
class ConversationTurnImage:
    content: bytes
    media_type: str
    digest: str


def turn_image_owner_scope(user_id: int, conversation_id: str) -> str:
    if not isinstance(user_id, int) or isinstance(user_id, bool) or not isinstance(conversation_id, str):
        raise ValueError("Invalid Turn image owner scope")
    if _rb.native_ext is not None:
        return _rb.native_ext.turn_image_owner_scope(int(user_id), conversation_id)
    return _ti("turn_image_owner_scope", user_id=int(user_id), conversation_id=conversation_id)


def decode_stored_turn_image(value: Any) -> ConversationTurnImage:
    if not isinstance(value, str) or not value:
        raise StorageError("database_integrity", "Stored Turn image payload must be non-empty base64")
    try:
        if _rb.native_ext is not None:
            content, media_type, digest = _rb.native_ext.decode_stored_turn_image(value)
            return ConversationTurnImage(bytes(content), media_type, digest)
        d = _ti("decode_stored_turn_image", value=value)
    except ValueError as error:
        raise StorageError("database_integrity", str(error)) from None
    return ConversationTurnImage(base64.b64decode(d["content_b64"]), d["media_type"], d["digest"])


__all__ = [
    "ConversationTurnImage", "ConversationTurnImageNotFound", "ConversationTurnImageStale",
    "decode_stored_turn_image", "turn_image_owner_scope",
]
