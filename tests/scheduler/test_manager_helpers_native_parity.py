"""Rust scheduler manager helpers via tofu-scheduler-cli."""
from __future__ import annotations

from datetime import datetime, timedelta

import pytest

from lib.scheduler import cron, manager

pytestmark = [pytest.mark.unit]


@pytest.mark.parametrize('task,expected', [
    ({'task_type': 'agent'}, 'last_poll_at'),
    ({'task_type': 'prompt'}, 'last_run'),
    ({}, 'last_run'),
    ({'task_type': None}, 'last_run'),
])
def test_claim_column(task, expected):
    assert manager._claim_column(task) == expected


@pytest.mark.parametrize('task,expected', [
    ({'user_id': 7}, 7),
    ({'user_id': '7'}, 7),
    ({'user_id': ' 7 '}, 7),
    ({'user_id': 1.9}, 1),
    ({}, ValueError),
    ({'user_id': 0}, ValueError),
    ({'user_id': -1}, ValueError),
    ({'user_id': 'x'}, ValueError),
    ({'user_id': None}, ValueError),
])
def test_owner_user_id(task, expected):
    if isinstance(expected, type):
        with pytest.raises(expected):
            manager._task_owner_user_id(task)
    else:
        assert manager._task_owner_user_id(task) == expected


@pytest.mark.parametrize('command,valid', [
    (None, False),
    ('', False),
    ('  ', False),
    ('do work', True),
])
def test_agent_command(command, valid):
    if valid:
        manager._require_agent_command(command)
    else:
        with pytest.raises(ValueError):
            manager._require_agent_command(command)


@pytest.mark.parametrize('task_type', ['command', 'python', 'prompt', 'agent', None])
@pytest.mark.parametrize('allow', [False, True])
def test_code_exec_allowed(monkeypatch, task_type, allow):
    import lib as lib_module
    monkeypatch.setattr(lib_module, 'SCHEDULER_ALLOW_CODE_EXEC', allow)
    if not allow and task_type in {'command', 'python'}:
        with pytest.raises(ValueError):
            manager._require_code_exec_allowed(task_type)
    else:
        manager._require_code_exec_allowed(task_type)


@pytest.mark.parametrize('current,new', [
    ('prompt', 'agent'), ('command', 'python'), ('agent', 'prompt'),
    ('command', 'project_wake'), ('project_wake', 'prompt'), (None, 'prompt'),
])
@pytest.mark.parametrize('allow', [False, True])
def test_schedulable_type_change(monkeypatch, current, new, allow):
    import lib as lib_module
    monkeypatch.setattr(lib_module, 'SCHEDULER_ALLOW_CODE_EXEC', allow)
    schedulable = {'command', 'python', 'prompt', 'agent'}
    ok = (
        current in schedulable
        and new in schedulable
        and (allow or new not in {'command', 'python'})
    )
    if ok:
        manager._require_schedulable_type_change(current, new)
    else:
        with pytest.raises(ValueError):
            manager._require_schedulable_type_change(current, new)


@pytest.mark.parametrize('schedule', [
    '*/5 * * * *',
    '0 9 * * 1-5',
    '0 0 31 2 *',
    '0 0 29 2 *',
    'bad',
    '* * * *',
    '60 * * * *',
])
def test_validate_cron_schedule(schedule):
    try:
        cron.validate_cron_expression(schedule)
        satisfiable = cron.next_cron_run(schedule) is not None
    except ValueError:
        satisfiable = False
    if satisfiable:
        assert manager.validate_schedule(schedule) is None
    else:
        with pytest.raises(ValueError):
            manager.validate_schedule(schedule)


def test_validate_once_schedule():
    future = (datetime.now() + timedelta(days=2)).strftime('%Y-%m-%d %H:%M')
    assert manager.validate_schedule(f'once:{future}') is None
    past = (datetime.now() - timedelta(days=2)).strftime('%Y-%m-%d %H:%M')
    with pytest.raises(ValueError):
        manager.validate_schedule(f'once:{past}')
