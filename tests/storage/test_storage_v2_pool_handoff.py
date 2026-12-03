"""Demand session ownership: no admission cap, bounded idle retention only.

The pool lives in Rust. This pins the user-visible contract through the Python
connector: a burst starts every caller at once (never a queue or host-sized
cap), and only the idle-retention target survives the burst.
"""

from __future__ import annotations

import threading
from concurrent.futures import ThreadPoolExecutor

import pytest

from lib.storage.v2_client import StorageV2Client

pytestmark = pytest.mark.unit

_SECRET = b's' * 48
_COUNT = 64


class _BurstAdapter:
    def __init__(self, peers: int):
        self.barrier = threading.Barrier(peers)
        self.active = 0
        self.maximum = 0
        self.lock = threading.Lock()

    def request(self, operation, body, command_id, deadline_unix_ms):
        with self.lock:
            self.active += 1
            self.maximum = max(self.maximum, self.active)
        try:
            self.barrier.wait(10)
        finally:
            with self.lock:
                self.active -= 1
        return {'status': 0, 'payload': {'ok': True}, 'error_code': None,
                'error_message': None, 'retryable': False}

    def request_many(self, requests, deadline_unix_ms):
        return [self.request(*request, None, 0) for request in requests]

    def probe_liveness(self):
        return True

    def set_timeout(self, _seconds):
        pass

    def close(self):
        pass


def test_a_burst_starts_every_caller_and_retains_only_the_idle_target():
    adapter = _BurstAdapter(_COUNT)
    client = StorageV2Client(
        '127.0.0.1', 0, _SECRET, owner_id=7, tenant_id=3,
        _transport_adapter=adapter)

    def read(_index):
        return client.query('record.get', {'key': 'k'})

    try:
        with ThreadPoolExecutor(max_workers=_COUNT) as executor:
            results = list(executor.map(read, range(_COUNT)))
        assert results == [{'ok': True}] * _COUNT
        assert adapter.maximum == _COUNT  # every caller was in flight together
        snapshot = client.resource_snapshot()
        assert snapshot['used'] == 0
        assert snapshot['idle'] == 4  # lean idle target, not a work cap
        assert snapshot['completed'] == _COUNT
    finally:
        client.close()
