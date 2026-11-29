"""Native scheduler manager helpers match the Python oracles."""
from __future__ import annotations

from datetime import datetime, timedelta

import pytest

from lib.scheduler import manager

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(manager._native is None,
                       reason='native scheduler extension absent'),
]


@pytest.mark.parametrize('task,expected', [
    ({'task_type': 'agent'}, 'last_poll_at'),
    ({'task_type': 'prompt'}, 'last_run'),
    ({}, 'last_run'),
    ({'task_type': None}, 'last_run'),
])
def test_claim_column(task, expected):
    assert manager._claim_column(task) == expected
    assert manager._claim_column(task) == manager._python_claim_column(task)


@pytest.mark.parametrize('task', [
    {'user_id': 7}, {'user_id': '7'}, {'user_id': ' 7 '},
    {'user_id': 1.9}, {}, {'user_id': 0}, {'user_id': -1},
    {'user_id': 'x'}, {'user_id': None},
])
def test_owner_user_id(task):
    try:
        expected = manager._python_task_owner_user_id(task)
    except Exception as error:
        with pytest.raises(type(error)):
            manager._task_owner_user_id(task)
    else:
        assert manager._task_owner_user_id(task) == expected


@pytest.mark.parametrize('command', [None, '', '  ', 'do work'])
def test_agent_command(command):
    try:
        manager._python_require_agent_command(command)
    except Exception as error:
        with pytest.raises(type(error)):
            manager._require_agent_command(command)
    else:
        manager._require_agent_command(command)


@pytest.mark.parametrize('task_type', ['command', 'python', 'prompt', 'agent', None])
@pytest.mark.parametrize('allow', [False, True])
def test_code_exec_allowed(monkeypatch, task_type, allow):
    import lib as lib_module
    monkeypatch.setattr(lib_module, 'SCHEDULER_ALLOW_CODE_EXEC', allow)
    try:
        manager._python_require_code_exec_allowed(task_type)
    except Exception as error:
        with pytest.raises(type(error)):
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
    try:
        manager._python_require_schedulable_type_change(current, new)
    except Exception as error:
        with pytest.raises(type(error)):
            manager._require_schedulable_type_change(current, new)
    else:
        manager._require_schedulable_type_change(current, new)


@pytest.mark.parametrize('schedule', [
    '*/5 * * * *', '0 9 * * 1-5', '0 0 31 2 *',
    '0 0 29 2 *', 'bad', '* * * *', '60 * * * *',
])
def test_validate_cron_schedule(schedule):
    try:
        expected = manager._python_validate_schedule(schedule)
    except Exception as error:
        with pytest.raises(type(error)):
            manager.validate_schedule(schedule)
    else:
        assert manager.validate_schedule(schedule) == expected


def test_validate_once_schedule():
    future = (datetime.now() + timedelta(days=2)).strftime('%Y-%m-%d %H:%M')
    assert manager.validate_schedule(f'once:{future}') is None
    past = (datetime.now() - timedelta(days=2)).strftime('%Y-%m-%d %H:%M')
    with pytest.raises(ValueError):
        manager.validate_schedule(f'once:{past}')
