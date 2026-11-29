"""Native run-and-record performs the command/log side effects in order."""
from __future__ import annotations

import pytest

from lib.scheduler import manager

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(manager._native is None,
                       reason='native scheduler extension absent'),
]


class _Client:
    def __init__(self):
        self.calls = []

    def command(self, operation, payload, command_id):
        self.calls.append((operation, payload, command_id))


def test_run_and_record_success():
    client, log = _Client(), []
    task = {'id': 't', 'user_id': 7, 'name': 'name'}

    def execute(received):
        assert received is task
        return True, 'ok'

    success, result = manager._native.run_and_record(
        task, execute, client, lambda: '2026-11-30T09:00:00', log.append)
    assert (success, result) == (True, 'ok')
    assert client.calls == [(
        'scheduler.task.record_result',
        {'task_id': 't', 'user_id': 7, 'now': '2026-11-30T09:00:00',
         'result': 'ok', 'success': True},
        'scheduler.result:t:2026-11-30T09:00:00',
    )]
    assert log == [{
        'task_id': 't', 'user_id': 7, 'task_name': 'name',
        'time': '2026-11-30T09:00:00', 'success': True, 'result': 'ok',
    }]


def test_run_and_record_failure_and_error_propagation():
    client, log = _Client(), []
    task = {'id': 2, 'user_id': '8', 'name': 'n'}
    assert manager._native.run_and_record(
        task, lambda _: (False, 'bad'), client, lambda: 'now', log.append) == (
            False, 'bad')
    assert client.calls[0][1]['success'] is False
    assert log[0]['success'] is False

    calls = []
    with pytest.raises(RuntimeError):
        manager._native.run_and_record(
            task, lambda _: (_ for _ in ()).throw(RuntimeError('boom')),
            _Client(), lambda: 'now', calls.append)
    assert calls == []
