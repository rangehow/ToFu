"""Native code-task execution preserves argv, formatting and exit semantics."""
from __future__ import annotations

from types import SimpleNamespace

import pytest

from lib.scheduler import manager

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(manager._native is None,
                       reason='native scheduler extension absent'),
]


class _Runner:
    def __init__(self, result):
        self.result = result
        self.calls = []

    def __call__(self, argv, **kwargs):
        self.calls.append((argv, kwargs))
        return self.result


def _run(task_type, *, stdout='ok', stderr='', code=0, error=None):
    runner = _Runner(SimpleNamespace(
        error=error, stdout=stdout, stderr=stderr, returncode=code))
    result = manager._native.run_code_task(
        task_type, 'cmd', 30, 'job', 'principal', '/cwd', 'stop',
        lambda command: ['sh', '-c', command], '/python', runner)
    return result, runner


def test_command_and_python_argv_and_formatting():
    assert _run('command')[0] == (True, 'ok')
    assert _run('command')[1].calls[0][0] == ['sh', '-c', 'cmd']
    assert _run('python')[0] == (True, 'ok')
    assert _run('python')[1].calls[0][0] == ['/python', '-c', 'cmd']
    assert _run('command', stdout='', stderr='')[0] == (True, '(exit code: 0)')
    assert _run('python', stdout='', stderr='')[0] == (True, '(exit code: 0)')
    assert _run('command', stdout='  ', stderr='')[0] == (True, '(exit code: 0)')
    assert _run('python', stdout='  ', stderr='')[0] == (True, '  ')


def test_command_error_and_stderr_are_preserved():
    assert _run('command', error='boom', code=1)[0] == (False, 'boom')
    assert _run('command', stdout='out', stderr='err', code=2)[0] == (
        False, 'out\n[stderr] err')
    assert _run('python', stdout='out', stderr='err', code=0)[0] == (
        True, 'out\n[stderr] err')


def test_runner_receives_bounded_process_arguments():
    _, runner = _run('command')
    _, kwargs = runner.calls[0]
    assert kwargs == {
        'max_runtime': 30, 'job_id': 'job', 'job_type': 'command',
        'principal': 'principal', 'cwd': '/cwd', 'cancel_event': 'stop',
    }
