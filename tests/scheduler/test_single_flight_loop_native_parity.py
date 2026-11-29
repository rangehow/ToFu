"""Native single-flight run loop drains pending reruns and stops cleanly."""
from __future__ import annotations

import threading

import pytest

from lib.scheduler import manager

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(manager._native is None,
                       reason='native scheduler extension absent'),
]


def _setup():
    registry = manager._native.ThreadRegistry()
    pending = manager._native.PendingReruns()
    registry['task'] = threading.current_thread()
    return registry, pending


def test_loop_runs_initial_then_single_pending_rerun():
    registry, pending = _setup()
    pending.put('task', {'id': 'task', 'n': 2})
    runs, errors, drops = [], [], []
    manager._native.run_single_flight(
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

    manager._native.run_single_flight(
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
    manager._native.run_single_flight(
        'task', {'id': 'task', 'n': 1}, runs.append,
        stop, registry, pending, None, drops.append)
    assert [item['n'] for item in runs] == [1]
    assert drops == ['task']
    assert registry.get('task') is None
    assert pending.take('task') is None
