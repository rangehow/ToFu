"""The runtime-bound recovery port through the Python boundary.

The Rust client owns the wait-while-alive loop, the live-authority retry budget
and the scope fence; the crate's own tests pin the timing table
(``tests/client.rs``, ``tests/policy.rs``). These tests pin the Python
boundary: the resolver is called with the pause, its ready generation answers
the replay, its exception reaches the caller, and a non-transient failure never
asks it.
"""

from __future__ import annotations

import asyncio

import pytest

from lib.storage.errors import StorageError
from lib.storage.v2_client import StorageV2Client

pytestmark = pytest.mark.unit

_SECRET = b's' * 48


class _Adapter:
    def __init__(self, responses: list):
        self.responses = list(responses)
        self.seen: list[tuple[str, str | None]] = []

    def request(self, operation, body, command_id, deadline_unix_ms):
        self.seen.append((operation, command_id))
        outcome = self.responses.pop(0)
        if isinstance(outcome, BaseException):
            raise outcome
        return outcome

    def request_many(self, requests, deadline_unix_ms):
        return [self.responses.pop(0) for _ in requests]

    def probe_liveness(self):
        return True

    def set_timeout(self, _seconds):
        pass

    def close(self):
        pass


class _Client(StorageV2Client):
    def __init__(self, adapter, **kwargs):
        self.adapter = adapter
        super().__init__(
            '127.0.0.1', 0, _SECRET,
            owner_id=kwargs.pop('owner_id', 1), tenant_id=1,
            _transport_adapter=adapter, **kwargs)


def _ok(payload) -> dict:
    return {'status': 0, 'payload': payload, 'error_code': None,
            'error_message': None, 'retryable': False}


def _unavailable(message='restarting') -> dict:
    return {'status': 1, 'payload': None, 'error_code': 'database_unavailable',
            'error_message': message, 'retryable': True}


def test_ready_generation_answers_the_replay_on_the_same_receipt():
    original = _Client(_Adapter([_unavailable()]))
    replacement = _Client(_Adapter([_ok({'version': 7})]))
    pauses = []
    original.bind_runtime_recovery(lambda pause: pauses.append(pause) or replacement)
    try:
        assert original.command(
            'record.put', {'namespace': 'n', 'key': 'k'}, 'one-receipt') == {
                'version': 7}
        assert pauses
        assert original.adapter.seen == [('record.put', 'one-receipt')]
        assert replacement.adapter.seen == [('record.put', 'one-receipt')]
    finally:
        original.close()
        replacement.close()


def test_scope_change_is_a_database_integrity_failure():
    original = _Client(_Adapter([_unavailable()]))
    foreign = _Client(_Adapter([]), owner_id=2)
    original.bind_runtime_recovery(lambda _pause: foreign)
    try:
        with pytest.raises(StorageError) as excinfo:
            original.query('record.get', {}, deadline=1.0)
        assert excinfo.value.code == 'database_integrity'
    finally:
        original.close()
        foreign.close()


def test_resolver_exception_reaches_the_caller_unchanged():
    original = _Client(_Adapter([_unavailable()]))

    def resolve(_pause):
        raise RuntimeError('runtime stopping')

    original.bind_runtime_recovery(resolve)
    try:
        with pytest.raises(RuntimeError, match='runtime stopping'):
            original.query('record.get', {}, deadline=1.0)
    finally:
        original.close()


def test_non_transient_failure_never_asks_the_resolver():
    original = _Client(_Adapter([{
        'status': 1, 'payload': None, 'error_code': 'database_conflict',
        'error_message': 'version moved', 'retryable': False}]))
    resolutions = []
    original.bind_runtime_recovery(lambda pause: resolutions.append(pause) or original)
    try:
        with pytest.raises(StorageError) as excinfo:
            original.command('record.put', {}, 'one-receipt')
        assert excinfo.value.code == 'database_conflict'
        assert resolutions == []
    finally:
        original.close()


def test_unsupervised_client_keeps_the_read_attempt_bound():
    adapter = _Adapter([_unavailable('starved')] * 3)
    client = _Client(adapter)
    try:
        with pytest.raises(StorageError) as excinfo:
            client.query('record.get', {}, deadline=1.0)
        assert excinfo.value.code == 'database_unavailable'
        assert len(adapter.seen) == 3
    finally:
        client.close()


def test_metrics_observe_without_waiting_on_liveness():
    adapter = _Adapter([_unavailable('starved')] * 3)
    client = _Client(adapter)
    resolutions = []
    client.bind_runtime_recovery(lambda pause: resolutions.append(pause) or client)
    try:
        assert client.metrics(deadline=1.0)['protocol'] == 'storage.v2'
        assert len(adapter.seen) == 3
        assert resolutions == []
    finally:
        client.close()


def test_event_loop_thread_keeps_the_attempt_bound():
    adapter = _Adapter([_unavailable('starved')] * 3)
    client = _Client(adapter)
    resolutions = []
    client.bind_runtime_recovery(lambda pause: resolutions.append(pause) or client)

    async def call():
        with pytest.raises(StorageError):
            client.query('record.get', {}, deadline=1.0)

    try:
        asyncio.run(call())
        assert len(adapter.seen) == 3
        assert resolutions == []
    finally:
        client.close()
