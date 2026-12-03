"""Parity between the Python facade and the raw Rust client.

The former ``lib/storage/v2_client.py`` owned transport, pool and replay. The
cutover moved those into ``packages/tofu-storage-client``; this suite pins the
public behavior that the move must not change.

Two paths answer every corpus row:

* :class:`lib.storage.v2_client.StorageV2Client`, the application boundary
  (owner injection, credential redaction, commit publication, readiness);
* the extension class directly through ``with_python_transport``, the same
  Rust core without the Python owners.

Each path gets its own scripted adapter with the same envelopes, so any
difference in value, classified failure, retry count or wire payload is a
boundary regression rather than a transport difference. The expected
outcomes are the pre-cutover Python client's contract, recorded in
``tests/storage/test_storage_v2_client.py`` before the Rust client was wired
in.
"""

from __future__ import annotations

from typing import Any

import pytest

from lib.storage.errors import StorageError
from lib.storage.v2_client import StorageV2Client
from lib.tool_results.credential_redaction import redact_value

pytestmark = pytest.mark.unit

_SECRET = b's' * 48
_OWNER = 7
_TENANT = 3


class _Adapter:
    def __init__(self, responses: list[Any]):
        self.responses = list(responses)
        self.seen: list[tuple[str, dict[str, Any], str | None]] = []
        self.calls = 0

    def request(self, operation, body, command_id, deadline_unix_ms):
        self.calls += 1
        self.seen.append((operation, dict(body), command_id))
        outcome = self.responses.pop(0)
        if isinstance(outcome, BaseException):
            raise outcome
        return outcome

    def request_many(self, requests, deadline_unix_ms):
        self.calls += 1
        for operation, body in requests:
            self.seen.append((operation, dict(body), None))
        outcome = self.responses.pop(0)
        if isinstance(outcome, BaseException):
            raise outcome
        return outcome

    def probe_liveness(self):
        return True

    def set_timeout(self, _seconds):
        pass

    def close(self):
        pass


class _FacadeClient(StorageV2Client):
    def __init__(self, adapter: _Adapter):
        self.adapter = adapter
        super().__init__(
            '127.0.0.1', 0, _SECRET, owner_id=_OWNER, tenant_id=_TENANT,
            timeout=1.0, _transport_adapter=adapter)


def _ok(payload: Any = None) -> dict[str, Any]:
    return {
        'status': 0, 'payload': payload,
        'error_code': None, 'error_message': None, 'retryable': False,
    }


def _err(code: str, message: str = 'boom', retryable: bool = False) -> dict[str, Any]:
    return {
        'status': 1, 'payload': None,
        'error_code': code, 'error_message': message, 'retryable': retryable,
    }


def _raw_client(adapter: _Adapter):
    from lib.storage._v2_native import load_native_client

    return load_native_client().StorageV2Client.with_python_transport(
        '127.0.0.1', 0, _SECRET, adapter,
        owner_id=_OWNER, tenant_id=_TENANT, timeout=1.0, read_attempts=3)


def _raw_error(error: BaseException) -> dict[str, Any]:
    return {
        'code': str(getattr(error, 'code', '')),
        'retryable': bool(getattr(error, 'retryable', False)),
        'retry_after_ms': getattr(error, 'retry_after_ms', None),
        'request_not_dispatched': bool(
            getattr(error, 'request_not_dispatched', False)),
    }


def _facade_error(error: StorageError) -> dict[str, Any]:
    return {
        'code': str(getattr(error, 'code', '')),
        'retryable': bool(getattr(error, 'retryable', False)),
        'retry_after_ms': getattr(error, 'retry_after_ms', None),
        'request_not_dispatched': bool(
            getattr(error, 'request_not_dispatched', False)),
    }


def _call_facade(facade: StorageV2Client, row: dict[str, Any]):
    try:
        if row['kind'] == 'query':
            return {'value': facade.query(row['operation'], row['payload'],
                                          deadline=1.0)}
        if row['kind'] == 'query_many':
            return {'value': facade.query_many(row['requests'], deadline=1.0)}
        if row['kind'] == 'command':
            return {'value': facade.command(row['operation'], row['payload'],
                                            row['command_id'], deadline=1.0)}
        if row['kind'] == 'maintenance':
            return {'value': facade.maintenance(row['operation'], row['payload'],
                                                deadline=1.0)}
    except StorageError as error:
        return {'error': _facade_error(error)}


def _call_raw(client, row: dict[str, Any]):
    try:
        if row['kind'] == 'query':
            return {'value': client.query(row['operation'], row['payload'], 1.0,
                                          None, True)}
        if row['kind'] == 'query_many':
            outcomes = client.query_many(row['requests'], 1.0)
            return {'value': [
                outcome if not isinstance(outcome, BaseException)
                else _raw_error(outcome)
                for outcome in outcomes
            ]}
        if row['kind'] == 'command':
            return {'value': client.command(row['operation'], row['payload'],
                                            row['command_id'], deadline=1.0)}
        if row['kind'] == 'maintenance':
            return {'value': client.maintenance(row['operation'], row['payload'],
                                                1.0)}
    except BaseException as error:
        return {'error': _raw_error(error)}


# Each row is one recorded pre-cutover behavior: (scripted envelopes, call,
# expected). The expected value is what the old Python client returned (or the
# classified failure it raised); the comment names the branch.
_CORPUS = [
    pytest.param(
        [_ok({'count': 4})],
        {'kind': 'query', 'operation': 'conversation.count', 'payload': {}},
        {'value': {'count': 4}},
        id='owner-injection-value',
    ),
    pytest.param(
        [_err('authority_scope_mismatch', 'scope')],
        {'kind': 'query', 'operation': 'conversation.count', 'payload': {}},
        {'error': {'code': 'database_forbidden', 'retryable': False,
                   'retry_after_ms': None, 'request_not_dispatched': False}},
        id='scope-mismatch-taxonomy',
    ),
    pytest.param(
        [_err('deadline_elapsed', 'slow', True), _ok({'ok': True})],
        {'kind': 'query', 'operation': 'conversation.count', 'payload': {}},
        {'value': {'ok': True}},
        id='deadline-retry',
    ),
    pytest.param(
        [_err('database_resource_exhausted', 'shed', True), _ok({'ok': True})],
        {'kind': 'query', 'operation': 'conversation.count', 'payload': {}},
        {'value': {'ok': True}},
        id='retryable-resource-shed',
    ),
    pytest.param(
        [_err('database_resource_exhausted', 'bound', False)],
        {'kind': 'query', 'operation': 'conversation.count', 'payload': {}},
        {'error': {'code': 'database_resource_exhausted', 'retryable': False,
                   'retry_after_ms': None, 'request_not_dispatched': False}},
        id='deterministic-resource-bound',
    ),
    pytest.param(
        [_err('database_busy', 'busy', True), _ok({'inserted': True})],
        {'kind': 'command', 'operation': 'record.put',
         'payload': {'namespace': 'n', 'key': 'k'}, 'command_id': 'cid'},
        {'value': {'inserted': True}},
        id='busy-command-same-receipt',
    ),
    pytest.param(
        [OSError('refused'), _ok({'applied': True})],
        {'kind': 'command', 'operation': 'record.put',
         'payload': {'namespace': 'n', 'key': 'k'}, 'command_id': 'cid'},
        {'value': {'applied': True}},
        id='availability-command-replay',
    ),
    pytest.param(
        [OSError('refused')],
        {'kind': 'maintenance', 'operation': 'project_brain.recovery.snapshot',
         'payload': {}},
        {'error': {'code': 'database_unavailable', 'retryable': True,
                   'retry_after_ms': 100, 'request_not_dispatched': False}},
        id='ambiguous-maintenance-no-replay',
    ),
    pytest.param(
        [[_ok({'n': 1}), _err('database_busy', 'busy', True), _ok({'n': 3})],
         _ok({'n': 2})],
        {'kind': 'query_many', 'requests': [
            ('record.get', {'key': '0'}), ('record.get', {'key': '1'}),
            ('record.get', {'key': '2'})]},
        {'value': [{'n': 1}, {'n': 2}, {'n': 3}]},
        id='query-many-transient-reread',
    ),
    pytest.param(
        [_ok({
            '_storageCommitContract': 'storage.committed-events/v1',
            'events': [{'contract': 'storage.commit-notice/v1',
                        'topic': 'conversation', 'userId': _OWNER,
                        'key': 'conv', 'sequence': 9}],
            'value': {'applied': True},
        })],
        {'kind': 'command', 'operation': 'conversation.create',
         'payload': {'user_id': _OWNER}, 'command_id': 'cid'},
        {'value': {'applied': True}},
        id='committed-envelope-unwrap',
    ),
    pytest.param(
        [_ok({'deletedAttempts': 1})],
        {'kind': 'command', 'operation': 'turn.cleanup', 'payload': {'limit': 5000},
         'command_id': 'cleanup'},
        {'value': 1},
        id='bounded-progress-unwrap',
    ),
]


@pytest.mark.parametrize(('script', 'row', 'expected'), _CORPUS)
def test_facade_and_raw_client_agree_with_the_recorded_behavior(
        script, row, expected):
    facade_adapter = _Adapter(script)
    raw_adapter = _Adapter(script)
    facade = _FacadeClient(facade_adapter)
    raw = _raw_client(raw_adapter)
    try:
        assert _call_facade(facade, row) == expected
        assert _call_raw(raw, row) == expected
        assert facade_adapter.calls == raw_adapter.calls
    finally:
        facade.close()
        raw.close()


@pytest.mark.parametrize(('script', 'row', 'expected'), _CORPUS)
def test_facade_and_raw_client_put_the_same_payload_on_the_wire(
        script, row, expected):
    facade_adapter = _Adapter(script)
    raw_adapter = _Adapter(script)
    facade = _FacadeClient(facade_adapter)
    raw = _raw_client(raw_adapter)
    try:
        _call_facade(facade, row)
        _call_raw(raw, row)
        explicit = row.get('command_id')
        def normalized(seen):
            return [
                (operation, payload,
                 command_id if explicit or command_id is None else '<generated>')
                for operation, payload, command_id in seen
            ]
        assert normalized(facade_adapter.seen) == normalized(raw_adapter.seen)
    finally:
        facade.close()
        raw.close()


def test_facade_injects_the_owner_and_the_raw_client_does_too():
    adapter = _Adapter([_ok({'count': 1})])
    raw_adapter = _Adapter([_ok({'count': 1})])
    facade = _FacadeClient(adapter)
    raw = _raw_client(raw_adapter)
    try:
        assert facade.query('conversation.count', {'key': 'k'}) == {'count': 1}
        assert raw.query('conversation.count', {'key': 'k'}, 1.0, None, True) == {'count': 1}
        assert adapter.seen[0][1] == {'key': 'k', 'user_id': _OWNER}
        assert raw_adapter.seen[0][1] == {'key': 'k', 'user_id': _OWNER}
    finally:
        facade.close()
        raw.close()


def test_facade_redacts_before_dispatch_and_the_raw_client_uses_the_same_payload(
        monkeypatch):
    secret = 'sk-parity-secret-0123456789'
    monkeypatch.setattr(
        'lib.tool_results.credential_redaction.known_credential_redactor',
        lambda owner_user_id=None: type('R', (), {
            'redact_value': staticmethod(
                lambda value: {'key': '[redacted credential: TEST]'})
        })())
    adapter = _Adapter([_ok({'applied': True})])
    raw_adapter = _Adapter([_ok({'applied': True})])
    facade = _FacadeClient(adapter)
    raw = _raw_client(raw_adapter)
    try:
        payload = {'key': secret}
        assert facade.command('record.put', payload, 'cid') == {'applied': True}
        redacted = redact_value(payload, owner_user_id=_OWNER)
        assert raw.command('record.put', redacted, 'cid', deadline=1.0) == {'applied': True}
        assert secret not in str(adapter.seen[0][1])
        assert adapter.seen[0][1] == raw_adapter.seen[0][1]
    finally:
        facade.close()
        raw.close()


def test_a_facade_only_operation_still_uses_the_rust_classification():
    """A commit envelope the Rust core rejects stays a protocol failure."""
    adapter = _Adapter([_ok({
        '_storageCommitContract': 'storage.committed-events/v2',
        'events': [], 'value': None,
    })])
    facade = _FacadeClient(adapter)
    try:
        with pytest.raises(StorageError) as excinfo:
            facade.command('conversation.create', {'user_id': _OWNER}, 'cid')
        assert excinfo.value.code == 'database_protocol_error'
    finally:
        facade.close()
