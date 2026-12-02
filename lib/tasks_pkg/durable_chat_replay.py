"""Owner-scoped durable chat task state and cursor replay.

This leaf service is the cold counterpart of the process-local chat
``TaskRuntime``.  It reads only declared storage operations, projects one
public task shape, and preserves producer-owned absolute event sequences.
Routes depend on this service instead of decoding ``task_results`` records or
inventing storage fallbacks themselves.
"""

from __future__ import annotations

import dataclasses
import json
from collections.abc import Mapping
from dataclasses import dataclass
from typing import Any

from lib.error_envelope import from_json as error_from_json
from lib.log import get_logger, task_log_tag
from lib.task_replay.task_replay import (
    TASK_REPLAY_TERMINAL_EVENT_TYPES,
    TASK_REPLAY_TERMINAL_STATUSES,
    TaskReplayPage,
    project_bounded_replay_payload,
    safe_replay_cursor,
)
from lib.tasks_pkg import _core_rust_bridge as _bridge
from lib.tasks_pkg.event_log import read_event_bounds, read_events


logger = get_logger(__name__)

DURABLE_CHAT_REPLAY_FETCH_LIMIT = 129
_RECOVERY_RETIRED_STATUS = 'interrupted'


def _positive_owner(value: Any) -> int | None:
    try:
        owner = int(value)
    except (TypeError, ValueError, OverflowError):
        return None
    return owner if owner > 0 else None


def _nonnegative_milliseconds(value: Any) -> int:
    try:
        return max(0, int(value or 0))
    except (TypeError, ValueError, OverflowError):
        return 0


def _json_object(value: Any, *, task_id: str, field: str) -> dict:
    if isinstance(value, Mapping):
        return dict(value)
    if not isinstance(value, str) or not value.strip():
        return {}
    try:
        decoded = json.loads(value)
    except (json.JSONDecodeError, TypeError, ValueError) as exc:
        logger.warning(
            '[DurableTaskReplay] invalid %s task=%s: %s',
            field,
            task_log_tag(task_id),
            exc,
        )
        return {}
    return dict(decoded) if isinstance(decoded, Mapping) else {}


def _owned_task_replay_record(
    task_id: str,
    *,
    user_id: int,
    include_terminal_payload: bool = False,
    include_metadata: bool = False,
) -> tuple[dict, int] | None:
    """Read the compact Sidecar replay projection for one exact owner."""
    if not isinstance(task_id, str) or not task_id:
        return None
    expected_owner = _positive_owner(user_id)
    if expected_owner is None:
        return None
    from lib.storage import get_storage_client

    value = get_storage_client().query(
        'task_results.replay_get', {
            'key': task_id,
            'user_id': expected_owner,
            'include_terminal_payload': bool(include_terminal_payload),
            'include_metadata': bool(include_metadata),
        },
        deadline=30,
    )
    if not isinstance(value, Mapping):
        return None
    value = dict(value)
    return value, _nonnegative_milliseconds(value.get('updated_at_ms'))


def persisted_chat_task_owner_matches(task_id: str, *, user_id: int) -> bool:
    """Check root/swarm-child access through the parent's durable owner row."""
    parent_task_id = task_id.partition('#agent:')[0] or task_id
    return _owned_task_replay_record(
        parent_task_id, user_id=user_id) is not None


@dataclass(frozen=True, slots=True)
class DurableChatTaskSnapshot:
    """One owner-checked task-result row plus its durable replay boundary."""

    task_id: str
    user_id: int
    status: str
    conv_id: str
    content: str
    thinking: str
    error: dict | None
    metadata: dict
    created_at_ms: int
    updated_at_ms: int
    completed_at_ms: int
    event_replay: dict[str, int]
    terminal_payload_loaded: bool

    @property
    def terminal(self) -> bool:
        return self.status in TASK_REPLAY_TERMINAL_STATUSES

    def public_task(self) -> dict:
        """Return the public task-state mapping consumed by ``_public_task``."""
        if not self.terminal_payload_loaded:
            raise RuntimeError(
                'public task state requires the complete task-result row')
        return _bridge.call(
            'model_and_replay.build_public_task',
            {
                'task_id': self.task_id,
                'status': self.status,
                'conv_id': self.conv_id,
                'content': self.content,
                'thinking': self.thinking,
                'error': self.error,
                'metadata': self.metadata,
                'created_at_ms': self.created_at_ms,
                'updated_at_ms': self.updated_at_ms,
                'completed_at_ms': self.completed_at_ms,
                'event_replay': dict(self.event_replay),
                'terminal': self.terminal,
            },
        )

    def replay_payload(self, cursor: Any) -> dict:
        """Read one bounded cold page and return the shared replay wire shape."""
        requested = safe_replay_cursor(cursor)
        base_cursor = int(self.event_replay['base_cursor'])
        boundary = int(self.event_replay['next_cursor'])
        effective = max(base_cursor, min(requested, boundary))
        rows = (
            read_events(
                self.task_id,
                since_event_id=effective - 1,
                limit=DURABLE_CHAT_REPLAY_FETCH_LIMIT,
                raise_on_error=True,
            )
            if effective < boundary else []
        )
        built = _bridge.call(
            'lifecycle_and_delivery.durable_replay_build_page_inputs',
            {
                'task_id': self.task_id,
                'status': self.status,
                'terminal': self.terminal,
                'created_at_ms': self.created_at_ms,
                'updated_at_ms': self.updated_at_ms,
                'completed_at_ms': self.completed_at_ms,
                'error': self.error,
                'metadata': self.metadata,
                'base_cursor': base_cursor,
                'boundary': boundary,
                'requested_cursor': requested,
                'rows': [
                    {
                        'event_id': row.get('event_id'),
                        'payload': (dict(row['payload'])
                                    if isinstance(row.get('payload'), Mapping)
                                    else row.get('payload')),
                    }
                    for row in rows
                ],
            },
            sanitize=True,
        )
        page = TaskReplayPage(
            events=built['events'],
            next_cursor=boundary,
            run_status=self.status,
            done=self.terminal,
            requested_cursor=requested,
            cursor_reset=bool(built['cursor_reset']),
        )
        payload = page.payload(built['extras'])
        return (
            self.enrich_terminal_payload(payload)
            if self.terminal_payload_loaded else payload
        )

    def with_terminal_payload(self) -> 'DurableChatTaskSnapshot':
        """Fetch cumulative content exactly once when a reader catches up."""
        if self.terminal_payload_loaded:
            return self
        # Only a row restart recovery retired needs the attempt identity it names.
        retired_conversation_row = (
            self.status == _RECOVERY_RETIRED_STATUS and bool(self.conv_id))
        owned = _owned_task_replay_record(
            self.task_id,
            user_id=self.user_id,
            include_terminal_payload=True,
            include_metadata=retired_conversation_row,
        )
        if owned is None:
            raise LookupError('durable task result disappeared during replay')
        value, record_updated_at_ms = owned
        snapshot = _snapshot_from_value(
            self.task_id,
            user_id=self.user_id,
            value=value,
            record_updated_at_ms=record_updated_at_ms,
            event_replay=self.event_replay,
            terminal_payload_loaded=True,
        )
        return _with_turn_projection(snapshot) if retired_conversation_row else snapshot

    def bounded_replay_payload(
        self,
        cursor: Any,
    ) -> tuple['DurableChatTaskSnapshot', dict]:
        """Project one HTTP/SSE page and upgrade only a caught-up terminal."""
        replay_payload = self.replay_payload(cursor)
        projected = project_bounded_replay_payload(replay_payload)
        snapshot = self
        if self.terminal and projected.get('caught_up'):
            snapshot = self.with_terminal_payload()
            projected = project_bounded_replay_payload(
                snapshot.enrich_terminal_payload(replay_payload))
        return snapshot, projected

    def enrich_terminal_payload(self, payload: dict) -> dict:
        """Attach cumulative truth only to a caught-up terminal projection."""
        if not self.terminal or not self.terminal_payload_loaded:
            return payload
        return _bridge.call(
            'model_and_replay.enrich_terminal_payload',
            {
                'payload': payload,
                'terminal': self.terminal,
                'terminal_payload_loaded': self.terminal_payload_loaded,
                'content': self.content,
                'thinking': self.thinking,
                'error': self.error,
                'terminal_event_types': sorted(TASK_REPLAY_TERMINAL_EVENT_TYPES),
            },
        )


def _snapshot_from_value(
    task_id: str,
    *,
    user_id: int,
    value: Mapping[str, Any],
    record_updated_at_ms: int,
    event_replay: dict[str, int],
    terminal_payload_loaded: bool,
) -> DurableChatTaskSnapshot:
    meta_raw = value.get('metadata')
    norm = _bridge.call(
        'lifecycle_and_delivery.durable_replay_normalize_snapshot',
        {
            'value': {
                'metadata': dict(meta_raw) if isinstance(meta_raw, Mapping) else meta_raw,
                'status': value.get('status'),
                'created_at': value.get('created_at'),
                'completed_at': value.get('completed_at'),
                'conv_id': value.get('conv_id'),
                'content': value.get('content'),
                'thinking': value.get('thinking'),
            },
            'record_updated_at_ms': record_updated_at_ms,
        },
        sanitize=True,
    )
    if norm.get('metadata_warning'):
        logger.warning(
            '[DurableTaskReplay] invalid metadata task=%s: %s',
            task_log_tag(task_id), norm['metadata_warning'],
        )
    return DurableChatTaskSnapshot(
        task_id=task_id,
        user_id=int(user_id),
        status=norm['status'],
        conv_id=norm['conv_id'],
        content=norm['content'],
        thinking=norm['thinking'],
        error=error_from_json(value.get('error')),
        metadata=norm['metadata'],
        created_at_ms=norm['created_at_ms'],
        updated_at_ms=norm['updated_at_ms'],
        completed_at_ms=norm['completed_at_ms'],
        event_replay=dict(event_replay),
        terminal_payload_loaded=bool(terminal_payload_loaded),
    )


def _bound_attempt(snapshot: DurableChatTaskSnapshot, metadata: Mapping[str, Any]):
    """The attempt a conversation row names, while that attempt still owns this task."""
    meta_dict = dict(metadata) if isinstance(metadata, Mapping) else {}
    pre = _bridge.call(
        'lifecycle_and_delivery.durable_replay_check_bound_attempt',
        {
            'terminal': snapshot.terminal,
            'status': snapshot.status,
            'conv_id': snapshot.conv_id,
            'task_id': snapshot.task_id,
            'metadata': meta_dict,
            'attempt': None,
        },
        sanitize=True,
    )
    if not pre['eligible']:
        return None
    from lib import turn_lifecycle
    try:
        attempt = turn_lifecycle.get_attempt(pre['attempt_id'], user_id=snapshot.user_id)
    except turn_lifecycle.LifecycleNotFound:
        return None
    post = _bridge.call(
        'lifecycle_and_delivery.durable_replay_check_bound_attempt',
        {
            'terminal': snapshot.terminal,
            'status': snapshot.status,
            'conv_id': snapshot.conv_id,
            'task_id': snapshot.task_id,
            'metadata': meta_dict,
            'attempt': dict(attempt) if isinstance(attempt, Mapping) else None,
        },
        sanitize=True,
    )
    return attempt if post['matched'] else None


def _with_turn_projection(snapshot: DurableChatTaskSnapshot) -> DurableChatTaskSnapshot:
    """Serve a running or restart-retired conversation attempt from its Turn and attempt."""
    attempt = _bound_attempt(snapshot, snapshot.metadata)
    if attempt is None:
        return snapshot
    from lib import turn_lifecycle
    try:
        turn = turn_lifecycle.get_turn(
            snapshot.conv_id, attempt['turnId'], user_id=snapshot.user_id)
    except turn_lifecycle.LifecycleNotFound:
        return snapshot
    merged = _bridge.call(
        'lifecycle_and_delivery.durable_replay_merge_turn_projection',
        {
            'attempt': dict(attempt),
            'turn': dict(turn) if isinstance(turn, Mapping) else {},
            'metadata': snapshot.metadata,
            'snapshot_updated_at_ms': snapshot.updated_at_ms,
        },
        sanitize=True,
    )
    if not merged['matched']:
        return snapshot
    return dataclasses.replace(
        snapshot,
        status=merged['status'],
        content=merged['content'],
        thinking=merged['thinking'],
        metadata=merged['metadata'],
        updated_at_ms=merged['updated_at_ms'],
    )


def load_durable_chat_task(
    task_id: str,
    *,
    user_id: int,
) -> DurableChatTaskSnapshot | None:
    """Load one owner-scoped chat snapshot and its exact event summary."""
    owned = _owned_task_replay_record(
        task_id,
        user_id=user_id,
        include_terminal_payload=True,
        include_metadata=True,
    )
    if owned is None:
        return None
    value, record_updated_at_ms = owned
    return _with_turn_projection(_snapshot_from_value(
        task_id,
        user_id=user_id,
        value=value,
        record_updated_at_ms=record_updated_at_ms,
        event_replay=read_event_bounds(task_id),
        terminal_payload_loaded=True,
    ))


def load_durable_chat_replay(
    task_id: str,
    *,
    user_id: int,
) -> DurableChatTaskSnapshot | None:
    """Load compact owner/status state for events/SSE without answer bytes."""
    owned = _owned_task_replay_record(task_id, user_id=user_id)
    if owned is None:
        return None
    value, record_updated_at_ms = owned
    snapshot = _snapshot_from_value(
        task_id,
        user_id=user_id,
        value=value,
        record_updated_at_ms=record_updated_at_ms,
        event_replay=read_event_bounds(task_id),
        terminal_payload_loaded=False,
    )
    if snapshot.terminal or not snapshot.conv_id:
        return snapshot
    # The compact projection omits the attempt identity the row names, so only a
    # running conversation row reads its metadata to report its attempt status.
    named = _owned_task_replay_record(task_id, user_id=user_id, include_metadata=True)
    metadata = _json_object((named or ({}, 0))[0].get('metadata'), task_id=task_id, field='metadata')
    attempt = _bound_attempt(snapshot, metadata)
    return snapshot if attempt is None else dataclasses.replace(
        snapshot, status=str(attempt['status']))


__all__ = [
    'DURABLE_CHAT_REPLAY_FETCH_LIMIT',
    'DurableChatTaskSnapshot',
    'load_durable_chat_replay',
    'load_durable_chat_task',
    'persisted_chat_task_owner_matches',
]
