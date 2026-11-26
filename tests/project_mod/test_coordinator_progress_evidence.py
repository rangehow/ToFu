"""Board progress evidence: live Worker time beside the board, stale rows named, never restatused."""
from copy import deepcopy

import pytest

from tests.project_mod.test_coordinator_board_attribution import (
    base_runtime, context, linked, runtime)

__all__ = ('base_runtime', 'context', 'linked', 'runtime')

pytestmark = pytest.mark.unit


def _await_birth(r, assignment_id):
    from lib.conversations.coordinator_births import BIRTHS_KEY
    birth = (r.task.get(BIRTHS_KEY) or {}).get(assignment_id)
    assert birth is not None and birth.done.wait(5), birth.failure if birth else None
    assert birth.failure is None, birth.failure


def _evidence(state, key):
    return next(row for row in state['progressEvidence'] if row['taskKey'] == key)


def test_running_delegation_projects_live_worker_time(linked, monkeypatch):
    r = linked
    result = r.call('delegate_project_work', **r.args)
    _await_birth(r, result['assignment_id'])
    row = r.c.repo.read(result['assignment_id'])
    attempt, turn = r.attempts[row['execution']['attemptId']], r.turns[row['execution']['turnId']]
    attempt.update(createdAt=1_700_000_000_000, startedAt=1_700_000_000_500)
    turn.update(createdAt=1_700_000_000_000, updatedAt=1_700_000_500_000)

    def attempt_get(attempt_id, *, user_id=None, include_execution_config=False):
        return deepcopy(r.attempts.get(attempt_id))
    monkeypatch.setattr('lib.turn_lifecycle.get_attempt', attempt_get)

    key = result['board_task_keys'][0]
    state = r.progress.read()
    evidence = _evidence(state, key)
    assert evidence['assignmentId'] == row['id']
    assert evidence['conversationId'] == row['request']['recipientId']
    assert evidence['phase'] == 'active'
    assert evidence['lastEvidenceAt'] == 1_700_000_500_000
    assert key not in state['stalledTaskKeys']
    assert key not in state['unverifiedTaskKeys']


def test_completed_row_keeps_its_worker_from_task_history(linked):
    r = linked
    result = r.call('delegate_project_work', **r.args)
    _await_birth(r, result['assignment_id'])
    key = result['board_task_keys'][0]
    before = r.progress.read_for_coordinator(r.board_scope)
    assert before['tasks'][before['taskKeys'].index(key)].get('blocker'), before['tasks']
    r.progress.publish(r.board_scope, {'changes': [{'title': r.args['title'], 'status': 'completed'}]})
    state = r.progress.read()
    evidence = _evidence(state, key)
    assert evidence['status'] == 'completed'
    assert evidence['phase'] == 'completed'
    assert evidence['assignmentId'] == result['assignment_id']
    assert evidence['source'] == 'history'
    from lib.conversations.coordinator_task_history import CoordinatorTaskHistory
    history = CoordinatorTaskHistory(7, '/project', client=r.c.repo.client,
                                     bindings=r.c.binding).read(group='completed')
    shown = next(task for task in history['tasks'] if task['key'] == key)
    assert shown['lastAssignmentId'] == result['assignment_id']


def test_stale_in_progress_is_ready_to_dispatch_and_never_restatused(linked):
    r = linked
    key = r.keys[0]
    r.progress.publish(r.board_scope, {'changes': [{
        'title': 'Outcome A', 'status': 'in_progress',
        'blocker': {'kind': 'next_action', 'action': 'Dispatch a Worker for outcome A'}}]})
    state = r.progress.read()
    evidence = _evidence(state, key)
    assert evidence['phase'] == 'ready_to_dispatch'
    assert key in state['stalledTaskKeys']
    assert key not in state['unverifiedTaskKeys']
    index = state['taskKeys'].index(key)
    assert state['board']['tasks'][index]['status'] == 'in_progress'


def test_unverified_and_limit_rows_are_not_called_running(linked):
    r = linked
    r.progress.publish(r.board_scope, {'changes': [{
        'title': 'Outcome B', 'status': 'pending',
        'blocker': {'kind': 'needs_external_resource', 'resource': 'GPU', 'check': 'nvidia-smi',
                    'unavailable': True, 'limit': 'no GPU is available now'}}]})
    state = r.progress.read()
    unlinked, limited = r.keys
    assert _evidence(state, unlinked)['phase'] == 'unverified'
    assert unlinked in state['unverifiedTaskKeys']
    assert unlinked not in state['stalledTaskKeys']
    assert _evidence(state, limited)['phase'] == 'limit'
    assert limited not in state['stalledTaskKeys']
    assert limited not in state['unverifiedTaskKeys']
    assert 'assignmentId' not in _evidence(state, unlinked)
