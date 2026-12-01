"""Bounded progress supervision for slow Storage Sidecar startup work."""

from __future__ import annotations

import json
import subprocess
import time

import pytest

from lib.storage.protocol import PROTOCOL_VERSION
from lib.storage.startup_control import (
    STARTUP_PROGRESS_TYPE,
    StartupProgress,
    encode_startup_progress,
    parse_startup_progress,
)
from lib.storage.supervisor import StorageSupervisor, _StartupDeadline


pytestmark = pytest.mark.unit


def test_startup_progress_envelope_round_trips_without_authority_details():
    encoded = encode_startup_progress(
        'fastpath.classic_seed.copy', 64, 128)
    message = json.loads(encoded)

    assert message['type'] == STARTUP_PROGRESS_TYPE
    assert parse_startup_progress(message) == StartupProgress(
        phase='fastpath.classic_seed.copy',
        completed_bytes=64,
        total_bytes=128,
        heartbeat=False,
    )
    assert 'database_path' not in message
    assert 'token' not in message


@pytest.mark.parametrize('message', [
    {
        'type': STARTUP_PROGRESS_TYPE,
        'protocol': 'future.storage',
        'phase': 'fastpath.copy',
        'completed_bytes': 1,
        'total_bytes': 2,
        'heartbeat': False,
    },
    {
        'type': STARTUP_PROGRESS_TYPE,
        'protocol': PROTOCOL_VERSION,
        'phase': '../authority',
        'completed_bytes': 1,
        'total_bytes': 2,
        'heartbeat': False,
    },
    {
        'type': STARTUP_PROGRESS_TYPE,
        'protocol': PROTOCOL_VERSION,
        'phase': 'fastpath.copy',
        'completed_bytes': 3,
        'total_bytes': 2,
        'heartbeat': False,
    },
])
def test_startup_progress_rejects_untrusted_control_fields(message):
    with pytest.raises(ValueError):
        parse_startup_progress(message)


def test_progress_renews_only_the_stall_deadline_not_the_hard_bound():
    deadline = _StartupDeadline(
        started_at=10.0, stall_timeout=5.0, hard_timeout=20.0)

    assert deadline.observe(StartupProgress(
        'fastpath.copy', 10, 100, False), now=14.0)
    assert deadline.remaining(18.0) == pytest.approx(1.0)
    # A duplicate observation is not progress and cannot keep a stuck copy up.
    assert not deadline.observe(StartupProgress(
        'fastpath.copy', 10, 100, False), now=18.0)
    assert deadline.remaining(19.0) == 0.0

    # An opaque fsync heartbeat may renew the stall watchdog, but never moves
    # the immutable hard deadline at t=30.
    assert deadline.observe(StartupProgress(
        'fastpath.fsync', 0, 0, True), now=19.0)
    assert deadline.remaining(23.0) == pytest.approx(1.0)
    assert deadline.observe(StartupProgress(
        'fastpath.fsync', 0, 0, True), now=23.0)
    assert deadline.observe(StartupProgress(
        'fastpath.fsync', 0, 0, True), now=27.0)
    assert deadline.remaining(29.5) == pytest.approx(0.5)
    assert 'hard timeout' in str(deadline.timeout_error(now=30.0))


def test_progress_rejects_regression_and_changed_phase_total():
    deadline = _StartupDeadline(
        started_at=0.0, stall_timeout=5.0, hard_timeout=20.0)
    deadline.observe(StartupProgress(
        'fastpath.copy', 10, 100, False), now=1.0)

    with pytest.raises(ValueError, match='backwards'):
        deadline.observe(StartupProgress(
            'fastpath.copy', 9, 100, False), now=2.0)
    with pytest.raises(ValueError, match='total changed'):
        deadline.observe(StartupProgress(
            'fastpath.copy', 11, 101, False), now=2.0)


class _DelayedStdout:
    def __init__(self, events: list[tuple[float, str]]) -> None:
        self._events = iter(events)
        self.read_count = 0

    def readline(self, _limit: int = -1) -> str:
        self.read_count += 1
        try:
            delay, line = next(self._events)
        except StopIteration:
            return ''
        time.sleep(delay)
        return line


class _FakeProcess:
    def __init__(self, events: list[tuple[float, str]]) -> None:
        self.stdout = _DelayedStdout(events)

    @staticmethod
    def wait(timeout: float | None = None) -> int:
        raise subprocess.TimeoutExpired('fake-sidecar', timeout)

    @staticmethod
    def poll() -> None:
        return None


def _line(payload: dict[str, object]) -> str:
    return json.dumps(payload, separators=(',', ':')) + '\n'


def test_supervisor_consumes_progress_before_the_final_ready_envelope():
    events = [
        (0.0, encode_startup_progress(
            'fastpath.copy', 0, 100) + '\n'),
        (0.02, encode_startup_progress(
            'fastpath.copy', 25, 100) + '\n'),
        (0.02, encode_startup_progress(
            'fastpath.copy', 75, 100) + '\n'),
        (0.02, _line({
            'type': 'storage.ready',
            'protocol': PROTOCOL_VERSION,
            'port': 12345,
            'backend': 'sqlite',
        })),
    ]
    supervisor = StorageSupervisor(
        startup_timeout=1.0, startup_stall_timeout=0.03)
    process = _FakeProcess(events)

    ready = supervisor._read_startup_envelope(process)

    assert isinstance(ready, dict)
    assert ready['type'] == 'storage.ready'
    assert process.stdout.read_count == len(events), (
        'the control reader must exit at ready instead of retaining one '
        'blocked daemon thread for the sidecar lifetime')


def test_supervisor_still_fails_a_progress_channel_that_stops_advancing():
    events = [
        (0.0, encode_startup_progress(
            'fastpath.copy', 10, 100) + '\n'),
        (0.2, encode_startup_progress(
            'fastpath.copy', 10, 100) + '\n'),
    ]
    supervisor = StorageSupervisor(
        startup_timeout=1.0, startup_stall_timeout=0.03)

    with pytest.raises(RuntimeError, match='stalled without progress'):
        supervisor._read_startup_envelope(_FakeProcess(events))
