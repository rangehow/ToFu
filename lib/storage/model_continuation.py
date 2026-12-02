"""Durable derived model context, never transcript authority.

Projection normalization, type-aware JSON comparison, witness hashing, and bounded
projection encoding run in pure Rust (`packages/tofu-storage-ops`).
"""
from __future__ import annotations

import json
import uuid

from lib.conversation_sync.model_context_limits import (
    MAX_ENTRY_BYTES,
    MAX_JSON_SAFE_INTEGER,
    MAX_MESSAGES,
    MAX_TURN_WITNESSES,
)
from lib.storage._ops_rust_bridge import call as _ops_call
from lib.storage.errors import StorageError
from lib.storage.generated_model_context_projection import (
    DISPLAY_ONLY_FIELDS as _DISPLAY_ONLY_FIELDS,
    ROUND_DISPLAY_ONLY_FIELDS as _ROUND_DISPLAY_ONLY_FIELDS,
    SEGMENT_DISPLAY_ONLY_FIELDS,
    TRANSLATED_SEGMENT_TYPES,
)
from lib.storage.turn_projection_pages import TurnProjectionRevisionMoved, read_paged_turn
from lib.storage_contracts.model_context_revision import model_context_revision

_SPEC_ARGS = {
    'display_only_fields': list(_DISPLAY_ONLY_FIELDS),
    'round_display_only_fields': list(_ROUND_DISPLAY_ONLY_FIELDS),
    'segment_display_only_fields': list(SEGMENT_DISPLAY_ONLY_FIELDS),
    'translated_segment_types': list(TRANSLATED_SEGMENT_TYPES),
}


def model_projection_for_context(projection):
    """Normalize only producer-owned display locations, never arbitrary JSON."""
    return _ops_call('storage.continuation.project_for_context', {'projection': projection, **_SPEC_ARGS})


def model_projections_equal(left, right):
    return bool(_ops_call(
        'storage.continuation.projections_equal',
        {'left': left, 'right': right, **_SPEC_ARGS},
    ))


def settled_witness(row):
    """Model-visible Turn witness; declared display-only locations are excluded."""
    mcr = model_context_revision(row) if ('modelContextRevision' in row or 'projectionRevision' in row) else None
    return _ops_call(
        'storage.continuation.settled_witness',
        {'row': row, 'model_context_revision': mcr, **_SPEC_ARGS},
    )


def encode_projection(projection):
    """Return bounded JSON or None; malformed/oversized input never replaces state."""
    if not isinstance(projection, dict):
        return None
    try:
        json.dumps(projection, allow_nan=False)
    except (TypeError, ValueError, RecursionError, UnicodeError):
        return None
    return _ops_call(
        'storage.continuation.encode_projection',
        {
            'projection': projection,
            'max_entry_bytes': MAX_ENTRY_BYTES,
            'max_messages': MAX_MESSAGES,
            'max_turn_witnesses': MAX_TURN_WITNESSES,
            'max_json_safe_integer': MAX_JSON_SAFE_INTEGER,
        },
    )


_MAX_CONTEXT_READ_ATTEMPTS = 3
_CONTEXT_CURSOR_OUTSIDE_SUFFIX = 'context page cursor is outside the selected suffix'


class _ContextPagingChanged(StorageError):
    """Only locally detected snapshot invalidation permits a complete restart."""

    def __init__(self):
        super().__init__('database_conflict', 'model context changed during paging')


class ModelContinuationStore:
    """Owner-scoped semantic storage port; selected-authority errors propagate."""

    def __init__(self, *, client=None):
        self._client = client

    @property
    def client(self):
        if self._client is not None:
            return self._client
        from lib.storage import get_storage_client
        return get_storage_client()

    def read_context(self, *, user_id, conversation_id, turn_id, replay=True):
        """Restart invalidated page assemblies; never mix different history versions."""
        for attempt in range(_MAX_CONTEXT_READ_ATTEMPTS):
            try:
                return self._read_context_once(
                    user_id=user_id, conversation_id=conversation_id,
                    turn_id=turn_id, replay=replay,
                )
            except _ContextPagingChanged:
                if attempt + 1 == _MAX_CONTEXT_READ_ATTEMPTS:
                    raise

    def _read_context_once(self, *, user_id, conversation_id, turn_id, replay):
        payload = {'user_id': user_id, 'conversation_id': conversation_id, 'turn_id': turn_id, 'replay': replay}
        first = self.client.query('turn.context.read', payload, deadline=5.0)
        if not isinstance(first, dict) or not first.get('supported'):
            return first
        first['turns'] = self._whole_turns(payload, first['turns'])
        if not first.get('nextTurnId'):
            return first
        turns = list(first['turns'])
        proof, covered, cursor = first['historyProof'], first['covered'], first['nextTurnId']
        seen = {row['turnId'] for row in turns}
        while cursor:
            if cursor != turns[-1]['turnId']:
                raise StorageError('database_protocol_error', 'model context cursor did not advance')
            try:
                page = self.client.query('turn.context.read', payload | {'after_turn_id': cursor}, deadline=5.0)
            except StorageError as exc:
                if exc.code == 'database_protocol_error' and str(exc) == _CONTEXT_CURSOR_OUTSIDE_SUFFIX:
                    raise _ContextPagingChanged() from exc
                raise
            if (not isinstance(page, dict) or not page.get('supported')
                    or page.get('historyProof') != proof or page.get('covered') != covered
                    or page.get('continuation') != first.get('continuation') or not page.get('turns')):
                raise _ContextPagingChanged()
            rows = self._whole_turns(payload, page['turns'])
            if any(row['turnId'] in seen for row in rows):
                raise _ContextPagingChanged()
            seen.update(row['turnId'] for row in rows)
            turns.extend(rows)
            first['proofEligible'] = first['proofEligible'] and page['proofEligible']
            cursor = page.get('nextTurnId')
        first['turns'] = turns
        first['nextTurnId'] = None
        return first

    def _whole_turns(self, payload, rows):
        turns = []
        for row in rows:
            head = row.get('pagedTurn')
            if head is None:
                turns.append(row)
                continue
            try:
                turn = read_paged_turn(
                    self.client, user_id=payload['user_id'],
                    conversation_id=payload['conversation_id'], turn_id=head['turnId'],
                    projection_revision=head['projectionRevision'], deadline=5.0,
                )
            except TurnProjectionRevisionMoved as exc:
                raise _ContextPagingChanged() from exc
            if turn is None or turn | {'projection': {
                k: v for k, v in turn['projection'].items() if k in head['projection']
            }} != head:
                raise _ContextPagingChanged()
            turns.append(turn)
        return turns

    def get(self, *, user_id, conversation_id, lane_id):
        return self.client.query('model_continuation.get', {
            'user_id': user_id, 'conversation_id': conversation_id, 'lane_id': lane_id,
        }, deadline=5.0)

    def put(self, *, user_id, conversation_id, lane_id, projection):
        if encode_projection(projection) is None:
            return False
        return bool(self.client.command('model_continuation.put', {
            'user_id': user_id, 'conversation_id': conversation_id,
            'lane_id': lane_id, 'projection': projection,
        }, command_id='model-continuation:' + uuid.uuid4().hex, deadline=5.0))

    def delete(self, *, user_id, conversation_id, lane_id):
        return bool(self.client.command('model_continuation.delete', {
            'user_id': user_id, 'conversation_id': conversation_id, 'lane_id': lane_id,
        }, command_id='model-continuation-delete:' + uuid.uuid4().hex, deadline=5.0))
