"""Busy flow control and the live-authority attempt budget.

The replay loop is Rust now. A supervised busy command rides the authority's
rotation past the standalone 16-attempt table; a client without a liveness
witness keeps that bound. Every replay carries the caller's receipt identity.
"""

from __future__ import annotations

import pytest

from lib.storage.errors import StorageError
from lib.storage.v2_client import StorageV2Client

pytestmark = pytest.mark.unit

_SECRET = b's' * 48


class _Adapter:
    def __init__(self, responses: list):
        self.responses = list(responses)
        self.seen: list[str | None] = []

    def request(self, operation, body, command_id, deadline_unix_ms):
        self.seen.append(command_id)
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
            '127.0.0.1', 0, _SECRET, owner_id=1, tenant_id=1,
            timeout=kwargs.pop('timeout', 2.0), _transport_adapter=adapter,
            **kwargs)


def _ok(payload) -> dict:
    return {'status': 0, 'payload': payload, 'error_code': None,
            'error_message': None, 'retryable': False}


def _busy() -> dict:
    return {'status': 1, 'payload': None, 'error_code': 'database_busy',
            'error_message': 'rotation is draining', 'retryable': True}


def test_a_supervised_busy_command_outlives_the_standalone_attempt_table():
    adapter = _Adapter([_busy() for _ in range(17)] + [_ok({'recovered': 8})])
    client = _Client(adapter)
    client.bind_runtime_recovery(lambda _pause: client)
    try:
        assert client.command(
            'turn.recover', {}, 'recovery-chunk', deadline=2) == {'recovered': 8}
        assert len(adapter.seen) == 18
        assert set(adapter.seen) == {'recovery-chunk'}
    finally:
        client.close()


def test_a_standalone_busy_command_keeps_the_sixteen_attempt_bound():
    adapter = _Adapter([_busy() for _ in range(16)] + [_ok({'late': True})])
    client = _Client(adapter)
    try:
        with pytest.raises(StorageError, match='rotation is draining'):
            client.command('turn.recover', {}, 'recovery-chunk', deadline=2)
        assert len(adapter.seen) == 16
        assert set(adapter.seen) == {'recovery-chunk'}
    finally:
        client.close()
