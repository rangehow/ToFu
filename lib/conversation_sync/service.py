"""Application service for authoritative snapshots and ordered replay.

All read adapters, lineage verification, cursor minting, and snapshot/page/
change/frame shaping execute in the pure-Rust `tofu-conversation-sync` engine.
"""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

from lib import boot_identity
from lib.conversation_sync import _rust_bridge as _rb
from lib.conversation_sync.cursor import (
    ConversationCursorError,
    ReplayPosition,
    decode_cursor,
)
from lib.conversation_sync.generated_contract import STREAM_POLICY
from lib.conversation_sync.repository import ConversationSyncRepository
from lib.conversation_sync.settings_policy import PRIVATE_CONVERSATION_SETTING_KEYS
from lib.conversation_sync.snapshot_query import ConversationSnapshotQuery
from lib.conversation_sync.turn_images import (
    ConversationTurnImage,
    ConversationTurnImageNotFound,
    ConversationTurnImageStale,
    decode_stored_turn_image,
    turn_image_owner_scope,
)
from lib.conversation_sync.validation import decode
from lib.storage.errors import StorageError
from lib.storage.generated_v2_semantics import CONVERSATION_SYNC_LINEAGE as _LINEAGE
from lib.task_replay.task_event_contract import (
    ATTEMPT_EVIDENCE_REFERENCE_KEY,
    attempt_evidence_reference,
)
from lib.turn_image_transport import MAX_TURN_IMAGES
from lib.turn_projection_segments import (
    change_without_provider_replay,
    public_change_with_stable_segments,
    public_value_with_stable_segments,
    snapshot_with_reference_tool_segments,
)

STREAMING_HEAD_READ_ATTEMPTS = 4
_sp = _rb.op("sync_protocol")
_PRIVATE_KEYS_SORTED = sorted(PRIVATE_CONVERSATION_SETTING_KEYS)
_LINEAGE_CONFIG = {**_LINEAGE, **STREAM_POLICY["cursorLineage"]["resetReasons"]}


def _backfill_legacy_observation_attempt_ids(turn: Any) -> Any:
    return _sp("backfill_legacy_observation_attempt_ids", turn=turn) if isinstance(turn, dict) else turn


def _drop_legacy_last_round_usage_attribution(turn: Any) -> Any:
    return _sp("drop_legacy_last_round_usage_attribution", turn=turn) if isinstance(turn, dict) else turn


TURN_READ_ADAPTERS: tuple[Callable[[Any], Any], ...] = (
    _backfill_legacy_observation_attempt_ids,
    _drop_legacy_last_round_usage_attribution,
)


def adapt_turn_read(turn: Any) -> Any:
    """Run the registered persisted-read adapters over one stored turn."""
    return _sp("adapt_turn_read", turn=turn) if isinstance(turn, dict) else turn


def _with_referenced_evidence(change: Any, repository: ConversationSyncRepository) -> Any:
    if not isinstance(change, dict) or change.get("type") != "attempt.event":
        return change
    payload = change.get("payload")
    attempt = payload.get("event") if isinstance(payload, dict) else None
    body = attempt.get("payload") if isinstance(attempt, dict) else None
    reference = attempt_evidence_reference(body) if isinstance(body, dict) else None
    if reference is None:
        return change
    resolved = {k: v for k, v in body.items() if k != ATTEMPT_EVIDENCE_REFERENCE_KEY}
    frame = repository.task_event(*reference)
    if frame is not None:
        resolved["event"] = frame
    return {**change, "payload": {**payload, "event": {**attempt, "payload": resolved}}}


class ConversationSyncNotFound(LookupError):
    pass


class ConversationTurnPageStale(RuntimeError):
    def __init__(self, current_sync_sequence: int | None, *, reason: str | None = None) -> None:
        super().__init__("Conversation history page cursor is stale")
        self.current_sync_sequence = current_sync_sequence
        self.reason = reason


class ConversationSyncService:
    """Pure orchestration over an injected, user-scoped repository."""

    def __init__(
        self,
        repository: ConversationSyncRepository,
        *,
        snapshot_query_factory: Callable[
            [Callable[..., dict[str, Any]]], ConversationSnapshotQuery
        ] = ConversationSnapshotQuery,
    ) -> None:
        self._repository = repository
        self._snapshot_query = snapshot_query_factory(self._load_authoritative_snapshot)

    @property
    def heartbeat_interval_ms(self) -> int:
        return int(STREAM_POLICY["heartbeatIntervalMs"])

    def snapshot(
        self, conversation_id: str, user_id: int, *,
        push_withheld: bool = False, segment_payload: str = "full",
        tool_payload: str = "full", provider_replay_payload: str = "full",
        turn_limit: int | None = None, include_artifact_hint: bool = False,
        max_projection_bytes: int = 0,
    ) -> dict[str, Any]:
        _sp("validate_snapshot_params", segment_payload=segment_payload, tool_payload=tool_payload,
            provider_replay_payload=provider_replay_payload, turn_limit=turn_limit)
        return self._snapshot_query.read(
            conversation_id, user_id, push_withheld=push_withheld, representation=segment_payload,
            project_representation=snapshot_with_reference_tool_segments if segment_payload == "refs" else None,
            project_representation_kwargs=(
                {
                    **({"lazy_tool_results": True} if tool_payload == "lazy" else {}),
                    **({"provider_replay": "none"} if provider_replay_payload == "none" else {}),
                    "owner_cache_scope": turn_image_owner_scope(user_id, conversation_id),
                } if segment_payload == "refs" else None
            ),
            turn_limit=turn_limit, include_artifact_hint=include_artifact_hint,
            max_projection_bytes=max_projection_bytes,
        )

    def _load_authoritative_snapshot(
        self, conversation_id: str, user_id: int, turn_limit: int | None = None, *,
        include_artifact_hint: bool = False, max_projection_bytes: int = 0,
    ) -> dict[str, Any]:
        options = {
            k: v for k, v in (
                ("turn_limit", turn_limit),
                ("include_artifact_hint", True if include_artifact_hint else None),
                ("max_projection_bytes", max_projection_bytes or None),
            ) if v is not None
        }
        stored = self._repository.snapshot(conversation_id, user_id, **options)
        if stored is None:
            raise ConversationSyncNotFound("Conversation not found")
        try:
            response = _sp(
                "assemble_snapshot_envelope", stored=dict(stored),
                conversation_id=conversation_id, user_id=int(user_id),
                server_boot_id=boot_identity.BOOT_ID, heartbeat_interval_ms=self.heartbeat_interval_ms,
                include_artifact_hint=bool(include_artifact_hint),
                private_setting_keys=_PRIVATE_KEYS_SORTED, lineage=_LINEAGE_CONFIG,
            )
        except ValueError as err:
            raise StorageError("database_protocol_error", str(err)) from None
        response["turns"] = public_value_with_stable_segments(response["turns"])
        return decode("ConversationSyncSnapshot", response)

    def round_directory(
        self, conversation_id: str, user_id: int, *, lane_id: str,
        expected_sync_sequence: int, offset: int = 0, limit: int = 50, anchor_turn_id: str = "",
    ) -> dict[str, Any]:
        sequence = expected_sync_sequence
        for _ in range(STREAMING_HEAD_READ_ATTEMPTS):
            stored = self._repository.round_directory(
                conversation_id, user_id, lane_id=lane_id, expected_sync_sequence=sequence,
                offset=offset, limit=limit, anchor_turn_id=anchor_turn_id,
            )
            if stored is None:
                raise ConversationSyncNotFound("Conversation not found")
            head = int(stored.get("syncSeq") or 0)
            if stored.get("stale") is not True or head < expected_sync_sequence:
                break
            sequence = head
        return decode("ConversationRoundDirectory", stored)

    def turn_page(
        self, conversation_id: str, user_id: int, *, lane_id: str,
        expected_sync_sequence: int, position: ReplayPosition | None = None,
        before_ordinal: int | None = None, limit: int = 64,
        segment_payload: str = "full", tool_payload: str = "full",
        provider_replay_payload: str = "full", max_projection_bytes: int = 0,
    ) -> dict[str, Any]:
        _sp("validate_turn_page_params", segment_payload=segment_payload,
            tool_payload=tool_payload, provider_replay_payload=provider_replay_payload)
        anchor = {"anchor_sequence": position.sequence} if position is not None and position.sequence else {}
        sequence = expected_sync_sequence
        for _ in range(STREAMING_HEAD_READ_ATTEMPTS):
            stored = self._repository.turn_page(
                conversation_id, user_id, lane_id=lane_id, expected_sync_sequence=sequence,
                before_ordinal=before_ordinal, limit=limit,
                **({"max_projection_bytes": max_projection_bytes} if max_projection_bytes else {}),
                **anchor,
            )
            if stored is None:
                raise ConversationSyncNotFound("Conversation not found")
            if stored.get("stale") is not True:
                break
            head = int(stored.get("syncSequence") or 0)
            if head < expected_sync_sequence:
                raise ConversationTurnPageStale(None, reason="cursor_invalid") if position is not None else ConversationTurnPageStale(head)
            sequence = head
        else:
            raise ConversationTurnPageStale(sequence)
        outcome = _sp(
            "assemble_turn_page_envelope", stored=dict(stored), conversation_id=conversation_id,
            user_id=int(user_id), lane_id=lane_id,
            position=(
                {"sequence": position.sequence, "epoch": position.epoch, "digest": position.digest}
                if position is not None else None
            ),
            lineage=_LINEAGE_CONFIG,
        )
        status = outcome["status"]
        if status == "stale":
            raise ConversationTurnPageStale(None, reason=outcome["message"])
        if status == "protocol_error":
            raise StorageError("database_protocol_error", outcome["message"])
        if status != "ok":
            raise ValueError(outcome["message"])
        response = outcome["response"]
        response["turns"] = public_value_with_stable_segments(response["turns"])
        if segment_payload == "refs":
            response = snapshot_with_reference_tool_segments(
                response, lazy_tool_results=tool_payload == "lazy",
                provider_replay=provider_replay_payload,
                owner_cache_scope=turn_image_owner_scope(user_id, conversation_id),
            )
        return decode("ConversationTurnPage", response)

    def turn_read(self, conversation_id: str, turn_id: str, user_id: int) -> dict[str, Any]:
        stored = self._repository.turn(conversation_id, turn_id, user_id)
        if stored is None:
            raise ConversationSyncNotFound("Conversation Turn not found")
        envelope = _sp("prepare_turn_read_envelope", stored=dict(stored))
        envelope["turn"] = public_value_with_stable_segments([envelope["turn"]])[0]
        return decode("ConversationTurnRead", envelope)

    def inspect_tool_effect(
        self, conversation_id: str, turn_id: str, user_id: int, *,
        operation_id: str, producer_task_id: str | None = None,
    ) -> dict[str, Any]:
        from .tool_effects import inspect_tool_effect
        stored = self._repository.turn(conversation_id, turn_id, user_id)
        if stored is None:
            raise ConversationSyncNotFound("Tool occurrence not found")
        outcome, reason = inspect_tool_effect(
            stored, conversation_id=conversation_id, operation_id=operation_id,
            producer_task_id=producer_task_id,
        )
        return decode("ConversationToolEffectInspection", _sp(
            "build_tool_effect_inspection_envelope", conversation_id=conversation_id,
            turn_id=turn_id, operation_id=operation_id, outcome=outcome, reason=reason,
        ))

    def turn_tool_result(
        self, conversation_id: str, turn_id: str, user_id: int, *,
        round_index: int, projection_revision: int,
    ) -> dict[str, Any]:
        from .tool_results import tool_result_from_turn
        stored = self._repository.turn(conversation_id, turn_id, user_id)
        if stored is None:
            raise ConversationSyncNotFound("Conversation tool result not found")
        return decode("ConversationTurnToolResult", tool_result_from_turn(
            stored, conversation_id=conversation_id, turn_id=turn_id,
            round_index=round_index, projection_revision=projection_revision,
        ))

    def turn_image(
        self, conversation_id: str, turn_id: str, user_id: int, *,
        projection_revision: int, image_index: int,
    ) -> ConversationTurnImage:
        if (
            not isinstance(conversation_id, str) or not isinstance(turn_id, str)
            or type(user_id) is not int or type(projection_revision) is not int
            or type(image_index) is not int or projection_revision > 2**63 - 1
        ):
            raise ValueError("Invalid conversation Turn image request")
        _rb.call("turn_image", {
            "action": "validate_request", "conversation_id": conversation_id, "turn_id": turn_id,
            "user_id": user_id, "projection_revision": projection_revision,
            "image_index": image_index, "max_turn_images": MAX_TURN_IMAGES,
        })
        stored = self._repository.turn_image(
            conversation_id, turn_id, user_id,
            projection_revision=projection_revision, image_index=image_index,
        )
        if stored is None:
            raise ConversationTurnImageNotFound("Conversation Turn image not found")
        if stored.get("stale") is True:
            raise ConversationTurnImageStale(int(stored.get("projectionRevision") or 0))
        return decode_stored_turn_image(stored.get("base64"))

    def position_from_cursor(self, conversation_id: str, user_id: int, cursor: str | None) -> ReplayPosition:
        return decode_cursor(conversation_id, user_id, cursor)

    def changes(
        self, conversation_id: str, user_id: int, *, after: ReplayPosition,
        limit: int = 500, diagnostic_payload: str = "full",
        provider_replay_payload: str = "full", max_bytes: int | None = None, cancellation=None,
    ) -> dict[str, Any]:
        if diagnostic_payload not in {"full", "none"}:
            raise ValueError("Invalid conversation diagnostic payload")
        _sp("require_provider_replay_payload", value=provider_replay_payload, segment_payload=None)
        page_options = {k: v for k, v in (("max_bytes", max_bytes), ("cancellation", cancellation)) if v is not None}
        stored = self._repository.changes(
            conversation_id, user_id, after_sequence=after.sequence, limit=limit, **page_options,
        )
        if stored is None:
            raise ConversationSyncNotFound("Conversation not found")
        try:
            processed = _sp(
                "process_changes_page", stored=dict(stored), conversation_id=conversation_id,
                user_id=int(user_id),
                after={"sequence": after.sequence, "epoch": after.epoch, "digest": after.digest},
                diagnostic_payload=diagnostic_payload, evidence_ref_key=ATTEMPT_EVIDENCE_REFERENCE_KEY,
                lineage=_LINEAGE_CONFIG,
            )
        except ValueError as err:
            raise StorageError("database_protocol_error", str(err)) from None
        if processed["kind"] == "reset":
            return {
                "head": processed["head"], "events": [], "cursors": [], "position": after,
                "cursor": processed["headCursor"], "headCursor": processed["headCursor"],
                "reset": self.reset_required(conversation_id, user_id, processed["headCursor"], reason=processed["reason"]),
                "hasMore": False,
            }
        events = processed["events"]
        if diagnostic_payload != "none":
            events = [_with_referenced_evidence(event, self._repository) for event in events]
        events = [public_change_with_stable_segments(event) for event in events]
        if provider_replay_payload == "none":
            events = [change_without_provider_replay(event) for event in events]
        for event in events:
            decode("ConversationChange", event)
        pos = processed["position"]
        return {
            "head": processed["head"], "events": events, "cursors": processed["cursors"],
            "position": ReplayPosition(int(pos["sequence"]), pos["epoch"], pos["digest"]),
            "cursor": processed["cursor"], "headCursor": processed["headCursor"],
            "reset": None, "hasMore": bool(processed["hasMore"]),
        }

    def reset_required(self, conversation_id: str, user_id: int, cursor: str, *, reason: str) -> dict[str, Any]:
        del user_id
        return decode("SyncResetRequired", _sp(
            "build_reset_required_frame", conversation_id=conversation_id, cursor=cursor, reason=reason,
        ))

    def heartbeat(
        self, conversation_id: str, user_id: int, cursor: str, *,
        degraded: bool, push_withheld: bool = False,
    ) -> dict[str, Any]:
        del user_id
        return decode("SyncHeartbeat", _sp(
            "build_heartbeat_frame", conversation_id=conversation_id, cursor=cursor,
            server_boot_id=boot_identity.BOOT_ID, degraded=bool(degraded), push_withheld=bool(push_withheld),
        ))


__all__ = [
    "ConversationCursorError",
    "ConversationSyncNotFound",
    "ConversationTurnPageStale",
    "ConversationSyncService",
]
