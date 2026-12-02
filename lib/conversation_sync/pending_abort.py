"""Owner-scoped cancellation fence for a command still entering the executor."""

from __future__ import annotations

import time
from typing import Any
import uuid

from lib.agent_core.storage_errors import StorageError
from lib.conversation_sync import _rust_bridge as _rb
from lib.identity import require_user_id

_NAMESPACE = "conversation.pending_abort.v1"


def _key(conversation_id: str, owner: int) -> str:
    return _rb.call("broker", {
        "action": "pending_abort_key",
        "conversation_id": conversation_id,
        "owner": int(owner),
    })


def _occurred_at(row: Any, owner: int, conversation_id: str) -> float:
    try:
        return float(_rb.call("broker", {
            "action": "validate_pending_abort_record",
            "row": _rb.encode_for_validation(row),
            "owner": int(owner),
            "conversation_id": conversation_id,
        }))
    except ValueError as err:
        raise StorageError("database_integrity", str(err)) from None


def mark_pending_abort(
    conversation_id: str, user_id: Any, *, occurred_at: float | None = None,
) -> float | None:
    if not conversation_id:
        return None
    from lib.storage import get_storage_client

    owner = require_user_id(user_id, context="conversation Stop fence")
    timestamp = time.time() if occurred_at is None else float(occurred_at)
    key = _key(conversation_id, owner)
    value = {"owner": owner, "conversationId": conversation_id, "occurredAt": timestamp}
    while True:
        row = get_storage_client(write=False).query(
            "record.get", {"namespace": _NAMESPACE, "key": key}
        )
        if row is not None and _occurred_at(row, owner, conversation_id) >= timestamp:
            return timestamp
        try:
            get_storage_client(write=True).command("record.put", {
                "namespace": _NAMESPACE, "key": key, "value": value,
                "expected_version": row["version"] if row else 0,
            }, "conversation-stop-fence:" + uuid.uuid4().hex)
            return timestamp
        except StorageError as exc:
            if exc.code != "database_conflict":
                raise


def was_pending_abort_after(
    conversation_id: str, user_id: Any, request_started_at: float | None,
) -> bool:
    if not conversation_id or request_started_at is None:
        return False
    from lib.storage import get_storage_client

    owner = require_user_id(user_id, context="conversation Stop fence")
    row = get_storage_client(write=False).query(
        "record.get", {"namespace": _NAMESPACE, "key": _key(conversation_id, owner)}
    )
    if row is None:
        return False
    return bool(_rb.call("broker", {
        "action": "pending_abort_is_active",
        "occurred_at": _occurred_at(row, owner, conversation_id),
        "request_started_at": float(request_started_at),
        "now": time.time(),
    }))


__all__ = ["mark_pending_abort", "was_pending_abort_after"]
