"""Native scheduler claim/queue helpers match the Python semantics."""
from __future__ import annotations

import pytest

from lib.scheduler import manager

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(manager._native is None,
                       reason='native scheduler extension absent'),
]


@pytest.mark.parametrize('task,now_text,claimant,interval', [
    ({'id': 't1', 'user_id': 7, 'task_type': 'command'},
     '2026-11-30T09:00:00', 'c1', 30),
    ({'id': 2, 'user_id': '8', 'task_type': 'agent'},
     '2026-11-30T09:00:00.123456', 'c2', 0.5),
    ({'id': 't3', 'user_id': 1, 'task_type': 'prompt'},
     '2026-11-30T09:00:00+08:00', 'c3', 30),
])
def test_claim_request(task, now_text, claimant, interval):
    operation, payload, command_id = manager._native.claim_request(
        task, now_text, claimant, interval)
    assert operation == 'scheduler.task.claim_due'
    assert payload == {
        'task_id': str(task['id']),
        'user_id': int(task['user_id']),
        'lane': 'poll' if task['task_type'] == 'agent' else 'run',
        'now': now_text,
        'minimum_interval_seconds': interval,
    }
    assert command_id == (
        f"scheduler.claim:{task['id']}:{now_text}:{claimant}")


@pytest.mark.parametrize('result,expected', [
    ({'claimed': True}, True),
    ({'claimed': 1}, True),
    ({'claimed': False}, False),
    ({'claimed': 0}, False),
    ({}, False),
])
def test_claim_outcome(result, expected):
    assert manager._native.claim_outcome(result) is expected


@pytest.mark.parametrize('existing', [None, set(), {'a'}, {'a', 'b'}])
def test_startup_queue_snapshot_complete(existing):
    queued = manager._native.startup_queue(existing, 'b')
    assert queued == (existing or set()) | {'b'}
    assert manager._native.startup_snapshot(existing) == (existing or set())
    completed = manager._native.startup_complete(existing, 'a')
    assert completed == (existing or set()) - {'a'}
