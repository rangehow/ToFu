"""Rate-limited client retry warnings.

A retrying RPC emits at most one WARNING per operation per throttle
interval (operation, attempt, delay, error class) instead of one line per
attempt — a sustained brownout stays diagnosable without log spam.
"""

from __future__ import annotations

import logging

import pytest

from lib.storage import client as v1_client_mod
from lib.storage import v2_client as v2_module
from lib.storage.errors import StorageError
from lib.storage.retry_log import RetryLogThrottle, retry_log_throttle
from lib.storage.v2_client import StorageV2Client

pytestmark = pytest.mark.unit

_SECRET = b's' * 48


class _FakeClock:
    def __init__(self):
        self.now = 1000.0

    def __call__(self):
        return self.now


def test_throttle_admits_once_per_key_per_interval():
    clock = _FakeClock()
    throttle = RetryLogThrottle(30.0, clock=clock)
    assert throttle.allow('query:conversation.count')
    assert not throttle.allow('query:conversation.count')
    assert not throttle.allow('query:conversation.count')
    # A different operation is throttled independently.
    assert throttle.allow('query:conversation.list')
    clock.now += 29.9
    assert not throttle.allow('query:conversation.count')
    clock.now += 0.2
    assert throttle.allow('query:conversation.count')


def test_throttle_key_cap_is_bounded():
    clock = _FakeClock()
    throttle = RetryLogThrottle(30.0, max_keys=4, clock=clock)
    for index in range(400):
        throttle.allow(f'op-{index}')
    assert len(throttle._last_emitted) <= 4


def test_shared_throttle_identity():
    assert retry_log_throttle() is retry_log_throttle()


class _BusyAdapter:
    calls: int = 0

    def request(self, operation, body, command_id, deadline_unix_ms):
        type(self).calls += 1
        return {
            'status': 1, 'payload': None, 'error_code': 'database_busy',
            'error_message': 'busy', 'retryable': True,
        }

    def request_many(self, requests, deadline_unix_ms):
        return [self.request(*request, None, 0) for request in requests]

    def probe_liveness(self):
        return True

    def set_timeout(self, _seconds):
        pass

    def close(self):
        pass


class _AdapterClient(StorageV2Client):
    def __init__(self, adapter):
        self.adapter = adapter
        super().__init__(
            '127.0.0.1', 0, _SECRET, owner_id=7, tenant_id=3,
            read_attempts=3, _transport_adapter=adapter)


def test_v2_retry_burst_emits_one_warning_per_operation(
        monkeypatch, caplog):
    # Isolate the process-shared throttle from other tests.
    fresh = RetryLogThrottle(30.0)
    monkeypatch.setattr(v2_module, 'retry_log_throttle', lambda: fresh)
    adapter = _BusyAdapter()
    client = _AdapterClient(adapter)
    with caplog.at_level(logging.WARNING, logger='lib.storage.v2_client'):
        with pytest.raises(StorageError):
            client.query('conversation.count', {}, deadline=5.0)
    assert _BusyAdapter.calls == 3
    warnings = [r for r in caplog.records
                if r.levelno == logging.WARNING
                and 'retrying query conversation.count' in r.getMessage()]
    assert len(warnings) == 1
    message = warnings[0].getMessage()
    assert 'attempt 2/3' in message
    assert 'database_busy' in message
    client.close()


def test_v1_retry_burst_emits_one_warning_per_operation(
        monkeypatch, caplog):
    fresh = RetryLogThrottle(30.0)
    monkeypatch.setattr(v1_client_mod, 'retry_log_throttle', lambda: fresh)
    attempts = []

    class _TimeoutClient(v1_client_mod.StorageClient):
        def _attempt(self, kind, operation, payload, *, timeout,
                     command_id, priority, cancellation=None):
            attempts.append(operation)
            raise StorageError(
                'database_timeout', 'request timed out', True, 1)

    client = _TimeoutClient(
        '127.0.0.1', 1, 't' * 40, timeout=0.05, read_attempts=5)
    with caplog.at_level(logging.WARNING, logger='lib.storage.client'):
        with pytest.raises(StorageError):
            client.query('conversation.count', {}, deadline=0.05)
    assert len(attempts) == 5
    warnings = [r for r in caplog.records
                if r.levelno == logging.WARNING
                and 'retrying query conversation.count' in r.getMessage()]
    assert len(warnings) == 1
    assert 'attempt 2/5' in warnings[0].getMessage()
