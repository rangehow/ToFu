"""Optional PyO3 single-flight loop tests (gated on optional tofu_scheduler wheel)."""
from __future__ import annotations

import threading

import pytest

try:
    import tofu_scheduler as _pyo3_native
except ImportError:
    _pyo3_native = None

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(_pyo3_native is None,
                       reason='optional PyO3 extension absent'),
]


def _setup():
    registry = _pyo3_native.ThreadRegistry()
    pending = _pyo3_native.PendingReruns()
    registry['task'] = threading.current_thread()
    return registry, pending


def test_loop_runs_initial_then_single_pending_rerun():
    registry, pending = _setup()
    pending.put('task', {'id': 'task', 'n': 2})
    runs, errors, drops = [], [], []
    _pyo3_native.run_single_flight(
        'task', {'id': 'task', 'n': 1}, runs.append,
        threading.Event(), registry, pending,
        lambda exc, tid: errors.append((exc, tid)),
        drops.append)
    assert [item['n'] for item in runs] == [1, 2]
    assert errors == [] and drops == []
    assert registry.get('task') is None
    assert pending.take('task') is None


def test_loop_reports_error_and_continues():
    registry, pending = _setup()
    pending.put('task', {'id': 'task', 'n': 2})
    runs, errors = [], []

    def execute(task):
        runs.append(task['n'])
        if task['n'] == 1:
            raise RuntimeError('boom')

    _pyo3_native.run_single_flight(
        'task', {'id': 'task', 'n': 1}, execute,
        threading.Event(), registry, pending,
        lambda exc, tid: errors.append((str(exc), tid)),
        None)
    assert runs == [1, 2]
    assert errors == [('boom', 'task')]


def test_stop_drops_pending_and_removes_registry():
    registry, pending = _setup()
    pending.put('task', {'id': 'task', 'n': 2})
    stop = threading.Event()
    stop.set()
    runs, drops = [], []
    _pyo3_native.run_single_flight(
        'task', {'id': 'task', 'n': 1}, runs.append,
        stop, registry, pending, None, drops.append)
    assert [item['n'] for item in runs] == [1]
    assert drops == ['task']
    assert registry.get('task') is None
    assert pending.take('task') is None
