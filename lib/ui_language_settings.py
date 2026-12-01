"""Owner-scoped durable mirror of the browser's UI-language choice.

The browser's i18n owner remains the only language picker. This record is the
last confirmed value available to background work, not another preference or
an inference from conversation history. Initialization is create-only;
explicit changes use a caller-observed revision so an older delayed request
cannot overwrite a newer successful selection.

Entry points: ``read_ui_language``, ``initialize_ui_language``,
``set_ui_language``. Dependencies: the configured storage authority, the
shared UI language manifest, and an explicit authenticated owner.
"""
from __future__ import annotations

import uuid
from collections.abc import Mapping

from lib.agent_core.storage_errors import StorageError
from lib.http_transport.ui_languages import UI_LANGUAGES
from lib.identity import require_user_id

_NAMESPACE = 'ui.language.mirror.v1'


def _client(client, *, write=False):
    if client is not None:
        return client
    from lib.storage import get_storage_client
    return get_storage_client(write=write)


def _payload(owner):
    return {'namespace': _NAMESPACE, 'key': str(owner), 'user_id': owner}


def _language(value):
    if not isinstance(value, str) or value not in UI_LANGUAGES:
        raise ValueError('language must be a selectable UI language')
    return value


def _redacted(error):
    """Keep the storage failure class and retry metadata without private text."""
    return StorageError(error.code, 'UI language storage operation failed',
                        retryable=error.retryable, retry_after_ms=error.retry_after_ms,
                        operation_id=error.operation_id,
                        request_not_dispatched=error.request_not_dispatched,
                        wire_code=error.wire_code)


def read_ui_language(owner, *, client=None):
    """Read a confirmed mirror, distinguishing a missing record from failure."""
    owner = require_user_id(owner, context='ui language')
    try:
        row = _client(client).query('record.get', _payload(owner))
    except StorageError as error:
        raise _redacted(error) from None
    if row is None:
        return {'ownerId': owner, 'language': None, 'revision': 0}
    if not isinstance(row, Mapping):
        raise StorageError('database_integrity', 'Invalid UI language mirror')
    value, revision = row.get('value'), row.get('version')
    if (not isinstance(value, Mapping) or type(value.get('owner')) is not int
            or value['owner'] != owner or value.get('language') not in UI_LANGUAGES
            or type(revision) is not int or revision < 1):
        raise StorageError('database_integrity', 'Invalid UI language mirror')
    return {'ownerId': owner, 'language': value['language'], 'revision': revision}


def set_ui_language(owner, language, expected_revision, *, client=None):
    """Commit one explicit choice if the caller's observed revision is current."""
    owner = require_user_id(owner, context='ui language')
    language = _language(language)
    if type(expected_revision) is not int or expected_revision < 0:
        raise ValueError('expected revision must be a nonnegative integer')
    current = read_ui_language(owner, client=client)
    if current['revision'] != expected_revision:
        raise StorageError('database_conflict', 'UI language revision changed')
    payload = {**_payload(owner), 'value': {'owner': owner, 'language': language},
               'expected_version': expected_revision}
    try:
        result = _client(client, write=True).command(
            'record.put', payload, 'ui-language:' + uuid.uuid4().hex)
    except StorageError as error:
        raise _redacted(error) from None
    revision = result.get('version') if isinstance(result, Mapping) else None
    if type(revision) is not int or revision != expected_revision + 1:
        raise StorageError('database_integrity', 'Invalid UI language write receipt')
    return {'ownerId': owner, 'language': language, 'revision': revision}


def initialize_ui_language(owner, language, *, client=None):
    """Create a first mirror only if none exists; return the winning value."""
    owner = require_user_id(owner, context='ui language')
    language = _language(language)
    current = read_ui_language(owner, client=client)
    if current['revision']:
        return current
    try:
        return set_ui_language(owner, language, 0, client=client)
    except StorageError as error:
        if error.code != 'database_conflict':
            raise
        return read_ui_language(owner, client=client)


__all__ = ['initialize_ui_language', 'read_ui_language', 'set_ui_language']
