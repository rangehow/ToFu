"""Rust code-task output formatting + optional PyO3 run_code_task tests."""
from __future__ import annotations

from types import SimpleNamespace

import pytest

from lib.scheduler import _rust_bridge

try:
    import tofu_scheduler as _pyo3_native
except ImportError:
    _pyo3_native = None

pytestmark = [pytest.mark.unit]


def test_rust_format_code_output_semantics():
    assert tuple(_rust_bridge.call('manager.format_code_output', {
        'task_type': 'command', 'stdout': 'ok', 'stderr': '', 'returncode': 0, 'error': None,
    })) == (True, 'ok')
    assert tuple(_rust_bridge.call('manager.format_code_output', {
        'task_type': 'command', 'stdout': '', 'stderr': '', 'returncode': 0, 'error': None,
    })) == (True, '(exit code: 0)')
    assert tuple(_rust_bridge.call('manager.format_code_output', {
        'task_type': 'command', 'stdout': '  ', 'stderr': '', 'returncode': 0, 'error': None,
    })) == (True, '(exit code: 0)')
    assert tuple(_rust_bridge.call('manager.format_code_output', {
        'task_type': 'python', 'stdout': '  ', 'stderr': '', 'returncode': 0, 'error': None,
    })) == (True, '  ')
    assert tuple(_rust_bridge.call('manager.format_code_output', {
        'task_type': 'command', 'stdout': '', 'stderr': '', 'returncode': 1, 'error': 'boom',
    })) == (False, 'boom')
    assert tuple(_rust_bridge.call('manager.format_code_output', {
        'task_type': 'command', 'stdout': 'out', 'stderr': 'err', 'returncode': 2, 'error': None,
    })) == (False, 'out\n[stderr] err')
    assert tuple(_rust_bridge.call('manager.format_code_output', {
        'task_type': 'python', 'stdout': 'out', 'stderr': 'err', 'returncode': 0, 'error': None,
    })) == (True, 'out\n[stderr] err')


class _Runner:
    def __init__(self, result):
        self.result = result
        self.calls = []

    def __call__(self, argv, **kwargs):
        self.calls.append((argv, kwargs))
        return self.result


@pytest.mark.skipif(_pyo3_native is None, reason='optional PyO3 extension absent')
def test_pyo3_run_code_task_argv_and_arguments():
    runner = _Runner(SimpleNamespace(error=None, stdout='ok', stderr='', returncode=0))
    result = _pyo3_native.run_code_task(
        'command', 'cmd', 30, 'job', 'principal', '/cwd', 'stop',
        lambda command: ['sh', '-c', command], '/python', runner)
    assert result == (True, 'ok')
    argv, kwargs = runner.calls[0]
    assert argv == ['sh', '-c', 'cmd']
    assert kwargs == {
        'max_runtime': 30, 'job_id': 'job', 'job_type': 'command',
        'principal': 'principal', 'cwd': '/cwd', 'cancel_event': 'stop',
    }
