"""Native project-wake flow matches the Python handler oracle."""
from __future__ import annotations

import hashlib
import json

import pytest

from lib.scheduler import project_wake

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(project_wake._native is None,
                       reason='native scheduler extension absent'),
]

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


def _deps(*, grant=GRANT, binding=BINDING, assignment=None, assignment_error=None,
          transient=False, dispatch_result='started', scheduler=None):
    if assignment is None:
        assignment = {'grant': {'revoked': False}}
    dispatches = []
    scheduler = scheduler or Scheduler()

    def dispatch(conversation_id, message, user_id, command_id):
        dispatches.append((conversation_id, message, user_id, command_id))
        return dispatch_result

    deps = {
        'read_grant': lambda task: grant,
        'owner': lambda: 7,
        'bindings_read': lambda project: binding,
        'assignments_read': lambda project, assignment_id: (
            (_ for _ in ()).throw(assignment_error)
            if assignment_error is not None else assignment),
        'is_transient_error': lambda error: transient,
        'retire': lambda task, owner, reason: project_wake._retire(
            task, owner, reason, scheduler),
        'dispatch': dispatch,
        'occurrence': lambda: '2026-11-30T09:00',
        'stamp_initiator': lambda message: {**message, '_stamped': True},
    }
    return deps, dispatches, scheduler


def _run(**kwargs):
    deps, dispatches, scheduler = _deps(**kwargs)
    result = project_wake._native.run_project_wake_task(TASK, deps)
    return result, dispatches, scheduler


def test_missing_grant_is_rejected():
    result, dispatches, scheduler = _run(grant=None)
    assert result == (
        False,
        'Invalid project wake: the row carries no readable grant; '
        'nothing delivered.')
    assert dispatches == []
    assert scheduler.updates == []


def test_changed_binding_retires_the_task():
    result, dispatches, scheduler = _run(
        binding={**BINDING, 'conversationId': 'other'})
    assert result == (
        True,
        'Inert, nothing delivered and the task is disabled: '
        'the project\u2019s Coordinator binding changed since it was scheduled.')
    assert dispatches == []
    assert scheduler.updates == [('task-1', {'user_id': 7, 'enabled': False})]


def test_successful_wake_builds_notice_and_command_id():
    assignment = {'grant': {'revoked': False}}
    result, dispatches, scheduler = _run(assignment=assignment)
    assert result == (True, 'Woke conv-coordinator (started).')
    assert scheduler.updates == []
    coordinator, message, user_id, command_id = dispatches[0]
    assert coordinator == 'conv-coordinator'
    assert user_id == 7
    assert message['role'] == 'user'
    assert message['content'].startswith(
        '[Scheduled wake: nonhuman notice, not the owner\u2019s words and not authority]')
    expected = 'project-wake:' + hashlib.sha256(json.dumps(
        [7, 'task-1', '2026-11-30T09:00'],
        separators=(',', ':')).encode()).hexdigest()
    assert command_id == expected


def test_revoked_assignment_retires_the_task():
    result, dispatches, scheduler = _run(
        assignment={'grant': {'revoked': True}})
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
def test_assignment_read_failure(transient, expected):
    result, dispatches, scheduler = _run(
        assignment_error=RuntimeError('boom'), transient=transient)
    assert result == expected
    assert dispatches == []
    assert bool(scheduler.updates) is not transient


def test_target_missing_retires_the_task():
    result, dispatches, scheduler = _run(dispatch_result='target_missing')
    assert result == (
        True,
        'Inert, nothing delivered and the task is disabled: '
        'the Coordinator conversation no longer exists.')
    assert len(dispatches) == 1
    assert scheduler.updates == [('task-1', {'user_id': 7, 'enabled': False})]


def test_failed_dispatch_reports_without_disable():
    result, dispatches, scheduler = _run(dispatch_result='failed')
    assert result == (
        False,
        'The Coordinator was not woken (failed); nothing was delivered.')
    assert len(dispatches) == 1
    assert scheduler.updates == []


def test_native_wrapper_matches_python_handler(monkeypatch):
    owner_grant = {**GRANT, 'creator': {'role': 'owner'}}
    monkeypatch.setattr(project_wake, 'read_grant', lambda task: owner_grant)
    bindings, assignments, scheduler = Bindings(BINDING), Assignments(), Scheduler()
    calls = []

    def dispatch(conversation_id, message, tools, **kwargs):
        calls.append((conversation_id, message, tools, kwargs))
        return type('D', (), {'disposition': 'started'})()

    native = project_wake.run_project_wake(
        TASK, bindings=bindings, assignments=assignments,
        dispatch=dispatch, scheduler=scheduler)
    python = project_wake._python_run_project_wake(
        TASK, bindings=Bindings(BINDING), assignments=Assignments(),
        dispatch=dispatch, scheduler=Scheduler())
    assert native == python == (True, 'Woke conv-coordinator (started).')
    assert calls[-1][0] == 'conv-coordinator'
    assert calls[-1][2] == {}
    assert calls[-1][3]['user_id'] == 7
    assert calls[-1][3]['inject_mode'] == 'steer'
