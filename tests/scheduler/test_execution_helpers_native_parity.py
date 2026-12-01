"""Rust claimed-task execution helpers via tofu-scheduler-cli."""
from __future__ import annotations

import pytest

from lib.scheduler import _rust_bridge

pytestmark = [pytest.mark.unit]


@pytest.mark.parametrize('task_type', ['agent', 'command', 'prompt', 'python', ''])
def test_run_claimed_kind(task_type):
    expected = 'proactive' if task_type == 'agent' else 'record'
    assert _rust_bridge.call('manager.run_claimed_kind', {'task_type': task_type}) == expected


def test_thread_name():
    assert _rust_bridge.call('manager.thread_name', {'task_id': 'task-1'}) == 'tofu-scheduled-task-1'


@pytest.mark.parametrize('task,success,result,now', [
    ({'id': 't', 'user_id': 7, 'name': 'n'}, True, 'ok',
     '2026-11-30T09:00:00'),
    ({'id': 2, 'user_id': '8', 'name': 'n'}, False, '',
     '2026-11-30T09:00:00.123456'),
    ({'id': 't', 'user_id': 1}, True, 'line\nnext', 'now'),
])
def test_run_result_request(task, success, result, now):
    operation, payload, command_id = _rust_bridge.call('manager.run_result_request', {
        'task': task, 'success': success, 'result': result, 'now_text': now,
    })
    assert operation == 'scheduler.task.record_result'
    assert payload == {
        'task_id': str(task['id']),
        'user_id': int(task['user_id']),
        'now': now,
        'result': result,
        'success': success,
    }
    assert command_id == f"scheduler.result:{task['id']}:{now}"


@pytest.mark.parametrize('result', ['', 'x', 'y' * 2500])
def test_execution_log_entry(result):
    task = {'id': 't', 'user_id': 7, 'name': 'name'}
    entry = _rust_bridge.call('manager.execution_log_entry', {
        'task': task, 'success': True, 'result': result,
        'now_text': '2026-11-30T09:00:00',
    })
    assert entry == {
        'task_id': 't',
        'user_id': 7,
        'task_name': 'name',
        'time': '2026-11-30T09:00:00',
        'success': True,
        'result': result[:2000],
    }
