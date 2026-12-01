"""Transactional turn-search projection outbox markers.

This leaf owns the idempotent dirty-set write shared by Turn mutations and
compaction archives. It deliberately imports no projection/event module so a
storage operation can enqueue a search rebuild without initializing the Turn
projection or execution event graph.
"""
from __future__ import annotations

import time
import uuid
from typing import TYPE_CHECKING

from lib.storage.errors import StorageError

if TYPE_CHECKING:
    from lib.storage_authority_sql.adapters.base import Session


_TURN_SEARCH_PROJECTION_NAME = "turn_search.v1"


def _mark_turn_search_projection_dirty(
    session: Session,
    *,
    entity_kind: str,
    user_id: int,
    entity_key: str,
) -> str:
    """Publish one idempotent dirty-set marker in the authority transaction.

    ``version_token`` is deliberately per-entity rather than a global
    sequence. A projection worker acknowledges only the token it read; if a
    newer mutation replaces the marker while materialization is in flight,
    the stale acknowledgement becomes a no-op and the entity is replayed.
    That gives SQLite and PostgreSQL the same crash/race semantics without a
    cross-tenant sequence hot spot.
    """
    if entity_kind not in {"turn", "conversation", "rebuild"}:
        raise StorageError(
            "database_internal", "Invalid turn-search projection entity"
        )
    key = str(entity_key or "")
    if not key or len(key) > 256:
        raise StorageError(
            "database_internal", "Invalid turn-search projection key"
        )
    token = uuid.uuid4().hex
    session.execute(
        "INSERT INTO storage_projection_outbox("
        "projection_name,entity_kind,user_id,entity_key,version_token,"
        "enqueued_at_ms) VALUES (?,?,?,?,?,?) "
        "ON CONFLICT(projection_name,entity_kind,user_id,entity_key) "
        "DO UPDATE SET version_token=excluded.version_token,"
        "enqueued_at_ms=excluded.enqueued_at_ms",
        (
            _TURN_SEARCH_PROJECTION_NAME,
            entity_kind,
            int(user_id),
            key,
            token,
            int(time.time() * 1000),
        ),
    )
    return token


def _mark_conversation_search_projection_dirty(
    session: Session, conversation_id: str, user_id: int,
) -> str:
    return _mark_turn_search_projection_dirty(
        session,
        entity_kind="conversation",
        user_id=int(user_id),
        entity_key=str(conversation_id),
    )


__all__ = [
    '_TURN_SEARCH_PROJECTION_NAME',
    '_mark_conversation_search_projection_dirty',
    '_mark_turn_search_projection_dirty',
]
