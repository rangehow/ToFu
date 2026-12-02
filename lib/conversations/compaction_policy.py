"""Application admission for manual compaction of owned conversations.

Key derivation and scheduled-marker integrity validation run single-path in
Rust via ``tofu-turn-lifecycle-cli``.
"""
from __future__ import annotations

from collections.abc import Mapping
import time
import uuid

from lib.conversations import _rust_bridge as _rb
from lib.storage.errors import StorageError
from lib.tasks_pkg.compaction._context_lifecycle import (
    COORDINATOR_COMPACTION_UNSUPPORTED,
    PROJECT_COMPACTION_UNSUPPORTED,
)

SCHEDULED_COMPACTION_NAMESPACE = 'conversation.working_view_compaction.v1'


def manual_compaction_rejection(conv_id, *, user_id, conversations, bindings,
                                messages=()):
    """Refuse loss of source Attempts, grants and canonical report identities."""
    document = conversations.get(conv_id, user_id=user_id, include_messages=False)
    if document is None:
        return 'not_found'
    settings = document.metadata.get('settings') or {}
    if not isinstance(settings, Mapping):
        raise StorageError('database_integrity', 'Invalid conversation settings')
    if str(conv_id).startswith('coordinator-') or any(
            isinstance(message, Mapping)
            and str(message.get('_turnKind') or '').startswith('coordinator_report.')
            for message in messages):
        return COORDINATOR_COMPACTION_UNSUPPORTED
    project = settings.get('projectPath')
    if not project:
        return None
    binding = bindings.read(project)
    if binding.get('conversationId') == conv_id:
        return COORDINATOR_COMPACTION_UNSUPPORTED
    if binding['revision'] > 0:
        return PROJECT_COMPACTION_UNSUPPORTED
    return None


def _scheduled_key(conv_id, user_id):
    return _rb.invoke('diagnostic', 'scheduled_compaction_key', conv_id=str(conv_id), user_id=int(user_id))


def _scheduled_row(client, conv_id, user_id):
    row = client().query('record.get', {
        'namespace': SCHEDULED_COMPACTION_NAMESPACE, 'key': _scheduled_key(conv_id, user_id)})
    if row is None:
        return None, 0
    res = _rb.invoke('diagnostic', 'validate_scheduled_compaction_row',
        row=row, conv_id=str(conv_id), user_id=int(user_id),
    )
    return res['value'], res['version']


def scheduled_working_view_compaction(conv_id, *, user_id, client):
    """Return the pending marker ``{requestId, requestedAt, reason, ...}`` or None."""
    return _scheduled_row(client, conv_id, user_id)[0]


def schedule_working_view_compaction(conv_id, *, user_id, reason, client):
    """Record one pending request; a request while one is pending returns it unchanged."""
    marker, _ = _scheduled_row(client, conv_id, user_id)
    if marker is not None:
        return {**marker, 'created': False}
    value = {'owner': int(user_id), 'conversationId': conv_id,
             'requestId': uuid.uuid4().hex, 'requestedAt': int(time.time() * 1000),
             'reason': str(reason)}
    try:
        client(write=True).command('record.put', {
            'namespace': SCHEDULED_COMPACTION_NAMESPACE,
            'key': _scheduled_key(conv_id, user_id), 'value': value,
            'expected_version': 0,
        }, 'working-view-compaction:' + value['requestId'])
    except StorageError as exc:
        if exc.code != 'database_conflict':
            raise
        marker, _ = _scheduled_row(client, conv_id, user_id)
        if marker is None:
            raise
        return {**marker, 'created': False}
    return {**value, 'created': True}


def clear_scheduled_working_view_compaction(conv_id, *, user_id, request_id, client):
    """Retire exactly ``request_id``; a newer or absent marker is left untouched."""
    marker, version = _scheduled_row(client, conv_id, user_id)
    if marker is None or marker['requestId'] != request_id:
        return False
    try:
        result = client(write=True).command('record.delete', {
            'namespace': SCHEDULED_COMPACTION_NAMESPACE,
            'key': _scheduled_key(conv_id, user_id), 'expected_version': version,
        }, 'working-view-compaction-clear:' + request_id)
    except StorageError as exc:
        if exc.code == 'database_conflict':
            return False
        raise
    return bool((result or {}).get('deleted'))
