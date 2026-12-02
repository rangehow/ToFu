"""Rust scheduler claim/queue helpers via tofu-scheduler-cli."""
from __future__ import annotations

import pytest

from lib.scheduler import _rust_bridge, manager

pytestmark = [pytest.mark.unit]


@pytest.mark.parametrize('task,now_text,claimant,interval', [
    ({'id': 't1', 'user_id': 7, 'task_type': 'command'},
     '2026-11-30T09:00:00', 'c1', 30),
    ({'id': 2, 'user_id': '8', 'task_type': 'agent'},
     '2026-11-30T09:00:00.123456', 'c2', 0.5),
    ({'id': 't3', 'user_id': 1, 'task_type': 'prompt'},
     '2026-11-30T09:00:00+08:00', 'c3', 30),
])
def test_claim_request(task, now_text, claimant, interval):
    operation, payload, command_id = _rust_bridge.call('manager.claim_request', {
        'task': task,
        'now_text': now_text,
        'claimant': claimant,
        'minimum_interval': interval,
    })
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
    assert _rust_bridge.call('manager.claim_outcome', {'result': result}) is expected


def test_startup_queue_snapshot_complete():
    mgr = manager.ScheduledTaskManager.__new__(manager.ScheduledTaskManager)
    assert mgr._take_startup_tasks() == set()
    mgr._queue_startup_task('a')
    mgr._queue_startup_task('b')
    assert mgr._take_startup_tasks() == {'a', 'b'}
    mgr._complete_startup_task('a')
    assert mgr._take_startup_tasks() == {'b'}
