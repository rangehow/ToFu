"""System-service task dispatch tests + optional PyO3 dispatch_service_task."""
from __future__ import annotations

import pytest

from lib.scheduler import _rust_bridge, manager

try:
    import tofu_scheduler as _pyo3_native
except ImportError:
    _pyo3_native = None

pytestmark = [pytest.mark.unit]


def test_service_task_metadata_comes_from_rust():
    meta = _rust_bridge.call('manager.service_task_metadata', {})
    assert set(meta['failures']) == set(manager._SERVICE_TASK_FAILURES)
    assert set(meta['log_messages']) == set(manager._SERVICE_TASK_LOG_MESSAGES)


def test_wrapper_dispatches_registered_handler(monkeypatch):
    calls = []

    def handler(task):
        calls.append(task)
        return True, 'ok'

    task = {'task_type': 'x'}
    monkeypatch.setattr(manager, '_SERVICE_TASK_HANDLERS', {'x': handler})
    monkeypatch.setattr(manager, '_SERVICE_TASK_FAILURES', {'x': 'failed'})
    monkeypatch.setattr(manager, '_SERVICE_TASK_LOG_MESSAGES', {'x': 'log'})
    assert manager._dispatch_service_task(task) == (True, 'ok')
    assert calls == [task]


def test_wrapper_catches_handler_failure(monkeypatch):
    def handler(task):
        raise RuntimeError('boom')

    task = {'task_type': 'x'}
    monkeypatch.setattr(manager, '_SERVICE_TASK_HANDLERS', {'x': handler})
    monkeypatch.setattr(manager, '_SERVICE_TASK_FAILURES', {'x': 'failed'})
    monkeypatch.setattr(manager, '_SERVICE_TASK_LOG_MESSAGES', {'x': 'log'})
    assert manager._dispatch_service_task(task) == (False, 'failed')


def test_wrapper_unknown_type_is_reported():
    assert manager._dispatch_service_task({'task_type': 'missing'}) == (
        False, 'Unknown task type: missing')


@pytest.mark.skipif(_pyo3_native is None, reason='optional PyO3 extension absent')
def test_pyo3_dispatch_service_task_checks():
    with pytest.raises(KeyError):
        _pyo3_native.dispatch_service_task({}, {}, {}, lambda *args: None)
    with pytest.raises(TypeError):
        _pyo3_native.dispatch_service_task(
            {'task_type': 'x'}, {'x': lambda task: 'bad'}, {}, lambda *args: None)
