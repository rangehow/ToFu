"""Project-wake flow tests exercising Rust wake engine through project_wake."""
from __future__ import annotations

import hashlib
import json

import pytest

from lib.project_dispatch import repository as dispatch_repo
from lib.scheduler import project_wake

pytestmark = [pytest.mark.unit]

TASK = {'id': 'task-1', 'name': 'Nightly', 'schedule': '0 9 * * *',
        'user_id': 7}
GRANT = {
    'projectPath': '/work/project',
    'coordinatorId': 'conv-coordinator',
    'reason': 'Check the nightly build.',
    'bindingRevision': 4,
    'creator': {
        'role': 'worker',
        'conversationId': 'conv-worker',
        'assignmentId': 'assignment-1',
    },
}
BINDING = {'availability': 'available', 'conversationId': 'conv-coordinator',
           'revision': 4}


class Scheduler:
    def __init__(self):
        self.updates = []

    def update_task(self, task_id, **kwargs):
        self.updates.append((task_id, kwargs))


class Bindings:
    def __init__(self, binding):
        self.binding = binding
        self.reads = []

    def read(self, project):
        self.reads.append(project)
        return self.binding


class Assignments:
    def __init__(self, row=None, error=None):
        self.row = row
        self.error = error
        self.reads = []

    def read(self, assignment_id):
        self.reads.append(assignment_id)
        if self.error is not None:
            raise self.error
        return self.row


def _run(monkeypatch, *, grant=GRANT, binding=BINDING, assignment=None,
         assignment_error=None, transient=False, dispatch_result='started'):
    if assignment is None and assignment_error is None:
        assignment = {'grant': {'revoked': False}}
    monkeypatch.setattr(project_wake, 'read_grant', lambda _task: grant)
    monkeypatch.setattr(dispatch_repo, 'transient_dispatch_failure', lambda _e: transient)
    monkeypatch.setattr(project_wake, '_occurrence', lambda _task: '2026-11-30T09:00')
    dispatches = []
    scheduler = Scheduler()

    def dispatch(conversation_id, message, tools, **kwargs):
        dispatches.append((conversation_id, message, tools, kwargs))
        return type('D', (), {'disposition': dispatch_result})()

    result = project_wake.run_project_wake(
        TASK,
        bindings=Bindings(binding),
        assignments=Assignments(assignment, error=assignment_error),
        dispatch=dispatch,
        scheduler=scheduler,
    )
    return result, dispatches, scheduler


def test_missing_grant_is_rejected(monkeypatch):
    result, dispatches, scheduler = _run(monkeypatch, grant=None)
    assert result == (
        False,
        'Invalid project wake: the row carries no readable grant; '
        'nothing delivered.')
    assert dispatches == []
    assert scheduler.updates == []


def test_changed_binding_retires_the_task(monkeypatch):
    result, dispatches, scheduler = _run(
        monkeypatch, binding={**BINDING, 'conversationId': 'other'})
    assert result == (
        True,
        'Inert, nothing delivered and the task is disabled: '
        'the project\u2019s Coordinator binding changed since it was scheduled.')
    assert dispatches == []
    assert scheduler.updates == [('task-1', {'user_id': 7, 'enabled': False})]


def test_successful_wake_builds_notice_and_command_id(monkeypatch):
    result, dispatches, scheduler = _run(monkeypatch)
    assert result == (True, 'Woke conv-coordinator (started).')
    assert scheduler.updates == []
    coordinator, message, tools, kwargs = dispatches[0]
    assert coordinator == 'conv-coordinator'
    assert tools == {}
    assert kwargs['user_id'] == 7
    assert kwargs['inject_mode'] == 'steer'
    assert message['role'] == 'user'
    assert message['content'].startswith(
        '[Scheduled wake: nonhuman notice, not the owner\u2019s words and not authority]')
    expected = 'project-wake:' + hashlib.sha256(json.dumps(
        [7, 'task-1', '2026-11-30T09:00'],
        separators=(',', ':')).encode()).hexdigest()
    assert kwargs['command_id'] == expected


def test_revoked_assignment_retires_the_task(monkeypatch):
    result, dispatches, scheduler = _run(
        monkeypatch, assignment={'grant': {'revoked': True}})
    assert result == (
        True,
        'Inert, nothing delivered and the task is disabled: '
        'the creating Worker\u2019s grant was revoked.')
    assert dispatches == []
    assert scheduler.updates == [('task-1', {'user_id': 7, 'enabled': False})]


@pytest.mark.parametrize('transient,expected', [
    (True, (False, 'The creating Worker\u2019s grant could not be read (boom); '
                   'nothing delivered.')),
    (False, (True, 'Inert, nothing delivered and the task is disabled: '
                   'the creating Worker\u2019s assignment is gone (boom).')),
])
def test_assignment_read_failure(monkeypatch, transient, expected):
    result, dispatches, scheduler = _run(
        monkeypatch,
        assignment_error=dispatch_repo.ProjectDispatchError('boom'),
        transient=transient,
    )
    assert result == expected
    assert dispatches == []
    assert bool(scheduler.updates) is not transient


def test_target_missing_retires_the_task(monkeypatch):
    result, dispatches, scheduler = _run(monkeypatch, dispatch_result='target_missing')
    assert result == (
        True,
        'Inert, nothing delivered and the task is disabled: '
        'the Coordinator conversation no longer exists.')
    assert len(dispatches) == 1
    assert scheduler.updates == [('task-1', {'user_id': 7, 'enabled': False})]


def test_failed_dispatch_reports_without_disable(monkeypatch):
    result, dispatches, scheduler = _run(monkeypatch, dispatch_result='failed')
    assert result == (
        False,
        'The Coordinator was not woken (failed); nothing was delivered.')
    assert len(dispatches) == 1
    assert scheduler.updates == []
