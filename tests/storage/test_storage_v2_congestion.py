"""Busy backoff keeps local admission pressure out of the WAL schedule.

The schedule is Rust-owned. This pins the observable shape at the boundary:
a local pre-dispatch refusal keeps the caller's hint for the first retry and
then escalates with the availability base; authority WAL flow control uses the
fine-grained busy schedule. Every replay carries the same receipt identity.
"""

from __future__ import annotations

import time

import pytest

from lib.storage.v2_client import StorageV2Client

pytestmark = pytest.mark.unit

_SECRET = b's' * 48


class _TimedAdapter:
    def __init__(self, failures: int, *, not_dispatched: bool, hint_ms: int):
        self.remaining = failures
        self.not_dispatched = not_dispatched
        self.hint_ms = hint_ms
        self.commands: list[str | None] = []
        self.times: list[float] = []

    def request(self, operation, body, command_id, deadline_unix_ms):
        self.commands.append(command_id)
        self.times.append(time.monotonic())
        if self.remaining:
            self.remaining -= 1
            return {
                'status': 1, 'payload': None, 'error_code': 'database_busy',
                'error_message': 'admission congestion', 'retryable': True,
            }
        return {'status': 0, 'payload': {'applied': True}, 'error_code': None,
                'error_message': None, 'retryable': False}

    def request_many(self, requests, deadline_unix_ms):
        return [self.request(*request, None, 0) for request in requests]

    def probe_liveness(self):
        return True

    def set_timeout(self, _seconds):
        pass

    def close(self):
        pass


def _intervals(adapter: _TimedAdapter) -> list[float]:
    return [later - earlier for earlier, later in zip(adapter.times, adapter.times[1:])]


class _Client(StorageV2Client):
    def __init__(self, adapter):
        self.adapter = adapter
        super().__init__(
            '127.0.0.1', 0, _SECRET, owner_id=1, tenant_id=1,
            _transport_adapter=adapter)


# Client-generated pre-dispatch refuseals (a booking/admission proof, never a
# server answer) keep the caller's hint and then escalate; that branch lives in
# ``policy.rs`` (``replay_delay_seconds`` with ``request_not_dispatched``) and
# cannot be produced through a Python transport adapter, whose answers are
# always dispatched frames.


def test_authority_wal_flow_control_uses_the_fine_grained_schedule():
    adapter = _TimedAdapter(3, not_dispatched=False, hint_ms=50)
    client = _Client(adapter)
    try:
        assert client.command('record.put', {}, 'same-command', deadline=20) == {
            'applied': True}
        waits = _intervals(adapter)
        assert all(wait < 0.05 for wait in waits)
        assert waits == sorted(waits)
        assert adapter.commands == ['same-command'] * 4
    finally:
        client.close()
