"""Native system-service dispatch matches the Python scheduler boundary."""
from __future__ import annotations

import pytest

from lib.scheduler import manager

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(manager._native is None,
                       reason='native scheduler extension absent'),
]


def _dispatch(task, handlers, failures, log):
    return manager._native.dispatch_service_task(
        task, handlers, failures, log)


def test_native_dispatch_calls_the_registered_handler():
    calls = []

    def handler(task):
        calls.append(task)
        return True, 'ok'

    task = {'task_type': 'x', 'id': 't'}
    assert _dispatch(task, {'x': handler}, {'x': 'failed'},
                     lambda *args: None) == (True, 'ok')
    assert calls == [task]


def test_native_dispatch_unknown_type_is_reported():
    assert _dispatch({'task_type': 'missing'}, {}, {},
                     lambda *args: None) == (
        False, 'Unknown task type: missing')


def test_native_dispatch_catches_and_logs_handler_failure():
    def handler(task):
        raise ValueError('boom')

    logs = []
    result = _dispatch({'task_type': 'x'}, {'x': handler},
                       {'x': 'x failed (see logs)'},
                       lambda task_type, exc_info: logs.append(
                           (task_type, exc_info)))
    assert result == (False, 'x failed (see logs)')
    assert logs[0][0] == 'x'
    exc_type, exc_value, traceback = logs[0][1]
    assert exc_type is ValueError
    assert isinstance(exc_value, ValueError)
    assert traceback is not None


def test_native_dispatch_requires_a_task_type():
    with pytest.raises(KeyError):
        _dispatch({}, {}, {}, lambda *args: None)


def test_native_dispatch_rejects_a_non_pair_result():
    with pytest.raises(TypeError):
        _dispatch({'task_type': 'x'}, {'x': lambda task: 'bad'}, {},
                  lambda *args: None)


def test_wrapper_matches_python_dispatcher(monkeypatch):
    calls = []

    def handler(task):
        calls.append(task)
        return True, 'ok'

    task = {'task_type': 'x'}
    monkeypatch.setattr(manager, '_SERVICE_TASK_HANDLERS', {'x': handler})
    monkeypatch.setattr(manager, '_SERVICE_TASK_FAILURES', {'x': 'failed'})
    monkeypatch.setattr(manager, '_SERVICE_TASK_LOG_MESSAGES', {'x': 'log'})
    native = manager._dispatch_service_task(task)
    with monkeypatch.context() as patch:
        patch.setattr(manager, '_native', None)
        oracle = manager._dispatch_service_task(task)
    assert native == oracle == (True, 'ok')
    assert calls == [task, task]


def test_wrapper_failure_matches_python_dispatcher(monkeypatch):
    def handler(task):
        raise RuntimeError('boom')

    task = {'task_type': 'x'}
    monkeypatch.setattr(manager, '_SERVICE_TASK_HANDLERS', {'x': handler})
    monkeypatch.setattr(manager, '_SERVICE_TASK_FAILURES', {'x': 'failed'})
    monkeypatch.setattr(manager, '_SERVICE_TASK_LOG_MESSAGES', {'x': 'log'})
    assert manager._dispatch_service_task(task) == (False, 'failed')
    with monkeypatch.context() as patch:
        patch.setattr(manager, '_native', None)
        assert manager._dispatch_service_task(task) == (False, 'failed')
