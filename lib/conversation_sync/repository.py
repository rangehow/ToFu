"""Storage-independent repository boundary for conversation synchronization."""

from __future__ import annotations

from collections.abc import Callable, Mapping
from typing import Any, Protocol

from lib.conversation_sync import _rust_bridge as _rb
from lib.event_envelope import check_event_readable, without_event_format_envelope
from lib.log import get_logger
from lib.storage import StorageClient
from lib.storage.errors import StorageError, is_resource_bound_refusal

logger = get_logger(__name__)
_UNBOUNDED_PAGES_REPORTED = False


class ConversationSyncRepository(Protocol):
    def snapshot(
        self, conversation_id: str, user_id: int, *,
        turn_limit: int | None = None, include_artifact_hint: bool = False,
        max_projection_bytes: int = 0,
    ) -> Mapping[str, Any] | None: ...

    def changes(
        self, conversation_id: str, user_id: int, *,
        after_sequence: int, limit: int, max_bytes: int | None = None, cancellation=None,
    ) -> Mapping[str, Any] | None: ...

    def round_directory(
        self, conversation_id: str, user_id: int, *, lane_id: str,
        expected_sync_sequence: int, offset: int = 0, limit: int = 50,
        anchor_turn_id: str = "",
    ) -> Mapping[str, Any] | None: ...

    def task_event(self, task_id: str, sequence: int) -> Mapping[str, Any] | None: ...

    def turn_page(
        self, conversation_id: str, user_id: int, *, lane_id: str,
        expected_sync_sequence: int, before_ordinal: int | None, limit: int,
        max_projection_bytes: int = 0, anchor_sequence: int = 0,
    ) -> Mapping[str, Any] | None: ...

    def turn(self, conversation_id: str, turn_id: str, user_id: int) -> Mapping[str, Any] | None: ...

    def turn_image(
        self, conversation_id: str, turn_id: str, user_id: int, *,
        projection_revision: int, image_index: int,
    ) -> Mapping[str, Any] | None: ...


def _storage_client(*, write: bool = False) -> StorageClient:
    from lib.storage import get_storage_client
    return get_storage_client(write=write)


def _check_mapping(result: Any, message: str) -> Mapping[str, Any] | None:
    if result is not None and not isinstance(result, Mapping):
        raise StorageError("database_protocol_error", message)
    return result


class SidecarConversationSyncRepository:
    """Semantic-operation adapter; SQL and backend dialect remain in sidecar."""

    def __init__(self, client_factory: Callable[..., StorageClient] = _storage_client) -> None:
        self._client_factory = client_factory

    def _client(self) -> StorageClient:
        return self._client_factory(write=False)

    def _query_window(self, operation: str, payload: dict[str, Any], limit_key: str) -> Any:
        client = self._client()
        while True:
            try:
                return client.query(operation, payload)
            except StorageError as exc:
                limit = payload.get(limit_key)
                if not is_resource_bound_refusal(exc) or not isinstance(limit, int):
                    raise
                next_limit = _rb.call("broker", {
                    "action": "next_reduced_window_limit", "current_limit": limit,
                })
                if next_limit is None:
                    raise
                logger.warning("Conversation read reducing window op=%s count=%s next_count=%s",
                               operation, limit, next_limit)
                payload = {**payload, limit_key: int(next_limit)}

    def snapshot(
        self, conversation_id: str, user_id: int, *,
        turn_limit: int | None = None, include_artifact_hint: bool = False,
        max_projection_bytes: int = 0,
    ) -> Mapping[str, Any] | None:
        payload: dict[str, Any] = {"conversation_id": conversation_id, "user_id": user_id}
        if turn_limit is not None:
            payload["turn_limit"] = int(turn_limit)
        if include_artifact_hint:
            payload["include_artifact_hint"] = True
        if max_projection_bytes:
            payload["max_projection_bytes"] = int(max_projection_bytes)
        return _check_mapping(
            self._query_window("turn.sync.snapshot", payload, "turn_limit"),
            "Invalid conversation sync snapshot result",
        )

    def changes(
        self, conversation_id: str, user_id: int, *,
        after_sequence: int, limit: int = 500, max_bytes: int | None = None, cancellation=None,
    ) -> Mapping[str, Any] | None:
        payload: dict[str, Any] = {
            "conversation_id": conversation_id, "user_id": user_id,
            "after": int(after_sequence), "limit": int(limit),
        }
        if max_bytes is not None:
            payload["max_bytes"] = int(max_bytes)
        options = {} if cancellation is None else {"cancellation": cancellation}
        result = _check_mapping(
            self._client().query("turn.sync.changes", payload, **options),
            "Invalid conversation sync change result",
        )
        global _UNBOUNDED_PAGES_REPORTED
        if (
            max_bytes is not None and result is not None
            and result.get("maxBytesApplied") is not True
            and not result.get("resetRequired")
            and not _UNBOUNDED_PAGES_REPORTED
        ):
            _UNBOUNDED_PAGES_REPORTED = True
            logger.warning(
                "turn.sync.changes ignored max_bytes=%d; the storage authority "
                "predates byte-bounded change pages conversation=%s",
                int(max_bytes), conversation_id,
            )
        return result

    def task_event(self, task_id: str, sequence: int) -> Mapping[str, Any] | None:
        rows = self._client().query("event.list", {
            "task_id": task_id, "after_sequence": int(sequence) - 1, "limit": 1,
        }) or []
        row = rows[0] if rows else None
        if (
            isinstance(row, Mapping) and row.get("sequence") == sequence
            and isinstance(row.get("event"), Mapping)
            and check_event_readable(row["event"]) == "ok"
        ):
            return without_event_format_envelope(row["event"])
        return None

    def round_directory(
        self, conversation_id: str, user_id: int, *, lane_id: str,
        expected_sync_sequence: int, offset: int = 0, limit: int = 50,
        anchor_turn_id: str = "",
    ) -> Mapping[str, Any] | None:
        return self._client().query("turn.sync.round_directory", {
            "conversation_id": conversation_id, "user_id": user_id, "lane_id": lane_id,
            "sync_sequence": expected_sync_sequence, "offset": offset,
            "limit": limit, "anchor_turn_id": anchor_turn_id,
        })

    def turn_page(
        self, conversation_id: str, user_id: int, *, lane_id: str,
        expected_sync_sequence: int, before_ordinal: int | None, limit: int = 64,
        max_projection_bytes: int = 0, anchor_sequence: int = 0,
    ) -> Mapping[str, Any] | None:
        payload: dict[str, Any] = {
            "conversation_id": conversation_id, "user_id": user_id, "lane_id": lane_id,
            "sync_sequence": int(expected_sync_sequence), "limit": int(limit),
        }
        if before_ordinal is not None:
            payload["before_ordinal"] = int(before_ordinal)
        if max_projection_bytes:
            payload["max_projection_bytes"] = int(max_projection_bytes)
        if anchor_sequence:
            payload["anchor_sequence"] = int(anchor_sequence)
        return _check_mapping(
            self._query_window("turn.sync.page", payload, "limit"),
            "Invalid conversation sync turn page result",
        )

    def turn(self, conversation_id: str, turn_id: str, user_id: int) -> Mapping[str, Any] | None:
        return _check_mapping(
            self._client().query("turn.get", {
                "conversation_id": conversation_id, "turn_id": turn_id, "user_id": user_id,
            }),
            "Invalid conversation Turn result",
        )

    def turn_image(
        self, conversation_id: str, turn_id: str, user_id: int, *,
        projection_revision: int, image_index: int,
    ) -> Mapping[str, Any] | None:
        return _check_mapping(
            self._client().query("turn.image.get", {
                "conversation_id": conversation_id, "turn_id": turn_id, "user_id": user_id,
                "projection_revision": int(projection_revision), "image_index": int(image_index),
            }),
            "Invalid conversation Turn image result",
        )


__all__ = ["ConversationSyncRepository", "SidecarConversationSyncRepository"]
