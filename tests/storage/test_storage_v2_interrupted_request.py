"""A failed exchange retires its session; a closed client opens nothing.

Session ownership moved into the Rust pool. These tests keep the
user-visible lifecycle at the Python boundary: a transport/protocol failure
must never return a half-consumed session to the pool, and a closed client's
health probe answers the synthetic envelope without dialing.
"""

from __future__ import annotations

import pytest

from lib.storage.v2_client import StorageV2Client

pytestmark = pytest.mark.unit

_SECRET = b's' * 48


class _Adapter:
    def __init__(self, responses: list):
        self.responses = list(responses)
        self.calls = 0
        self.probes = 0

    def request(self, operation, body, command_id, deadline_unix_ms):
        self.calls += 1
        outcome = self.responses.pop(0)
        if isinstance(outcome, BaseException):
            raise outcome
        return outcome

    def request_many(self, requests, deadline_unix_ms):
        return [self.responses.pop(0) for _ in requests]

    def probe_liveness(self):
        self.probes += 1
        return True

    def set_timeout(self, _seconds):
        pass

    def close(self):
        pass


class _Client(StorageV2Client):
    def __init__(self, adapter):
        self.adapter = adapter
        super().__init__(
            '127.0.0.1', 0, _SECRET, owner_id=7, tenant_id=3,
            read_attempts=1, _transport_adapter=adapter)


def _ok(payload) -> dict:
    return {'status': 0, 'payload': payload, 'error_code': None,
            'error_message': None, 'retryable': False}


def test_a_failed_exchange_is_not_returned_to_the_idle_pool():
    adapter = _Adapter([RuntimeError('interrupted frame'), _ok({'count': 1})])
    client = _Client(adapter)
    try:
        with pytest.raises(Exception):
            client.query('conversation.count', {})
        assert client.query('conversation.count', {}) == {'count': 1}
        # The broken session was retired, not probed and reused.
        assert adapter.calls == 2 and adapter.probes == 0
    finally:
        client.close()


def test_closed_client_health_does_not_open_a_new_session():
    adapter = _Adapter([])
    client = _Client(adapter)
    client.close()
    assert client.health(deadline=1.0) == {
        'ready': False,
        'backend': 'tofudb',
        'protocol': 'storage.v2',
        'owner_id': 7,
        'tenant_id': 3,
        'probe_error': 'database_unavailable',
    }
    assert adapter.calls == 0
