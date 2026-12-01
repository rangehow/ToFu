"""Rust run-and-record flow tests + optional PyO3 run_and_record parity."""
from __future__ import annotations

import pytest

from lib.scheduler import manager

try:
    import tofu_scheduler as _pyo3_native
except ImportError:
    _pyo3_native = None

pytestmark = [pytest.mark.unit]


class _Client:
    def __init__(self):
        self.calls = []

    def command(self, operation, payload, command_id):
        self.calls.append((operation, payload, command_id))


def test_manager_run_and_record_uses_rust_result_and_log(monkeypatch):
    client = _Client()
    mgr = manager.ScheduledTaskManager.__new__(manager.ScheduledTaskManager)
    mgr._execution_log = []
    mgr._log_lock = __import__('threading').Lock()

    class _FixedDt:
        @staticmethod
        def now():
            class _Now:
                @staticmethod
                def isoformat():
                    return '2026-11-30T09:00:00'
            return _Now()

    monkeypatch.setattr(manager, '_scheduler_client', lambda *, write=False: client)
    monkeypatch.setattr(manager, 'datetime', _FixedDt)
    monkeypatch.setattr(mgr, '_execute_task', lambda task, **kw: (True, 'ok'))

    task = {'id': 't', 'user_id': 7, 'name': 'name'}
    mgr._run_and_record(task)
    assert client.calls == [(
        'scheduler.task.record_result',
        {'task_id': 't', 'user_id': 7, 'now': '2026-11-30T09:00:00',
         'result': 'ok', 'success': True},
        'scheduler.result:t:2026-11-30T09:00:00',
    )]
    assert mgr._execution_log == [{
        'task_id': 't', 'user_id': 7, 'task_name': 'name',
        'time': '2026-11-30T09:00:00', 'success': True, 'result': 'ok',
    }]


@pytest.mark.skipif(_pyo3_native is None, reason='optional PyO3 extension absent')
def test_pyo3_run_and_record_failure_and_error_propagation():
    client, log = _Client(), []
    task = {'id': 2, 'user_id': '8', 'name': 'n'}
    assert _pyo3_native.run_and_record(
        task, lambda _: (False, 'bad'), client, lambda: 'now', log.append) == (
            False, 'bad')
    assert client.calls[0][1]['success'] is False
    assert log[0]['success'] is False

    calls = []
    with pytest.raises(RuntimeError):
        _pyo3_native.run_and_record(
            task, lambda _: (_ for _ in ()).throw(RuntimeError('boom')),
            _Client(), lambda: 'now', calls.append)
    assert calls == []
