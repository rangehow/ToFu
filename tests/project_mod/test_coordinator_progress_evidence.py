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


def _read(r, scopes=frozenset({'chat'})):
    from lib.identity import PrincipalContext
    return r.progress.read(principal=PrincipalContext(
        kind='user', subject_id='7', owner_user_id=7, tenant_id='tenant-a', scopes=scopes))


def test_legacy_store_without_versioned_assignment_does_not_promote_work_evidence(linked, monkeypatch):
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
    state = _read(r)
    evidence = _evidence(state, key)
    assert evidence['assignmentId'] == row['id']
    # This unit fixture only implements the legacy unversioned in-memory
    # record port. Its apparent running state cannot prove a generation.
    assert evidence['phase'] == 'unknown'
    assert 'conversationId' not in evidence and 'lastEvidenceAt' not in evidence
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
    state = _read(r)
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
    state = _read(r)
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
    state = _read(r)
    unlinked, limited = r.keys
    assert _evidence(state, unlinked)['phase'] == 'unverified'
    assert unlinked in state['unverifiedTaskKeys']
    assert unlinked not in state['stalledTaskKeys']
    assert _evidence(state, limited)['phase'] == 'limit'
    assert limited not in state['stalledTaskKeys']
    assert limited not in state['unverifiedTaskKeys']
    assert 'assignmentId' not in _evidence(state, unlinked)


def test_board_read_stops_when_the_requester_disconnects(linked, monkeypatch):
    from lib.identity import PrincipalContext
    from lib.project_dispatch.service import HistoryBuildCancelled
    from lib.conversations import coordinator_progress_evidence, coordinator_work_evidence
    r = linked
    disconnected = False
    progress_calls = []

    def work_evidence(*args, **kwargs):
        nonlocal disconnected
        disconnected = True
        return coordinator_work_evidence.unknown_evidence()

    def progress_evidence(*args, **kwargs):
        progress_calls.append(True)
        return [], [], []

    monkeypatch.setattr(coordinator_work_evidence, 'read_evidence', work_evidence)
    monkeypatch.setattr(coordinator_progress_evidence, 'read_progress_evidence', progress_evidence)
    with pytest.raises(HistoryBuildCancelled):
        r.progress.read(principal=PrincipalContext(
            kind='user', subject_id='7', owner_user_id=7, tenant_id='tenant-a',
            scopes=frozenset({'chat'})), cancelled=lambda: disconnected)
    assert progress_calls == []


def test_without_chat_scope_the_link_is_visible_but_dispatch_evidence_is_not(linked):
    r = linked
    result = r.call('delegate_project_work', **r.args)
    _await_birth(r, result['assignment_id'])
    key = result['board_task_keys'][0]
    state = _read(r, scopes=frozenset({'conversations'}))
    evidence = _evidence(state, key)
    assert evidence['assignmentId'] == result['assignment_id']
    assert evidence['phase'] == 'unknown'
    assert 'lastEvidenceAt' not in evidence and 'conversationId' not in evidence
    assert key not in state['stalledTaskKeys'] and key not in state['unverifiedTaskKeys']


def test_every_new_delegation_and_completed_row_is_linked(linked):
    """The ledger's coverage metric on this code path: 3/3 delegations, 3/3 completed rows."""
    r = linked
    made = []
    for number in range(3):
        result = r.call('delegate_project_work', **{
            **r.args, 'title': f'Delegated outcome {number}',
            'idempotency_key': f'metric-{number}'})
        _await_birth(r, result['assignment_id'])
        made.append(result)
    keys = []
    for item in made:
        request = r.c.repo.read(item['assignment_id'])['request']
        assert len(request['boardTaskKeys']) == 1
        keys.append(request['boardTaskKeys'][0])
    assert len(set(keys)) == 3
    board = r.progress.read_for_coordinator(r.board_scope)
    for key in keys:
        title = board['tasks'][board['taskKeys'].index(key)]['title']
        r.progress.publish(r.board_scope, {'changes': [{'title': title, 'status': 'completed'}]})
    state = _read(r)
    completed = [row for row in state['progressEvidence']
                 if row['taskKey'] in keys]
    assert len(completed) == 3
    assert all(row['status'] == 'completed' and row.get('assignmentId') == item['assignment_id']
               for row, item in zip(completed, made))


def test_ended_and_delivered_in_progress_rows_are_stalled_while_active_and_unknown_are_not(linked, monkeypatch):
    from lib.conversations import coordinator_progress_evidence as evidence_mod

    r = linked
    r.progress.publish(r.board_scope, {'summary': 'Mixed in-progress phases', 'tasks': [
        {'title': 'Task ended', 'status': 'in_progress'},
        {'title': 'Task delivered', 'status': 'in_progress'},
        {'title': 'Task active', 'status': 'in_progress'},
        {'title': 'Task unknown', 'status': 'in_progress'},
        {'title': 'Task ready', 'status': 'in_progress',
         'blocker': {'kind': 'next_action', 'action': 'Dispatch a worker for Task ready'}},
    ]})
    board = r.progress.read_for_coordinator(r.board_scope)
    key_ended, key_delivered, key_active, key_unknown, key_ready = board['taskKeys']

    def _link(title, key, idem):
        out = r.call('delegate_project_work', **{
            **r.args, 'title': title, 'idempotency_key': idem, 'board_task_keys': [key]})
        _await_birth(r, out['assignment_id'])
        return out['assignment_id']

    id_ended = _link('Task ended', key_ended, 'phase-ended')
    id_delivered = _link('Task delivered', key_delivered, 'phase-delivered')
    id_active = _link('Task active', key_active, 'phase-active')
    id_unknown = _link('Task unknown', key_unknown, 'phase-unknown')

    phases = {id_ended: 'ended', id_delivered: 'delivered', id_active: 'active', id_unknown: 'unknown'}
    head = r.progress.current()[2]
    monkeypatch.setattr(evidence_mod, '_assignment_phase',
                        lambda service, row, evidence=None: phases[row['id']])
    monkeypatch.setattr(evidence_mod, '_last_evidence',
                        lambda repo, row, evidence=None: 1_700_000_000_000)

    rows, stalled, unverified = evidence_mod.read_progress_evidence(
        7, '/project', r.board_scope, head, client=r.c.repo.client, bindings=r.c.binding,
        hydrate=True, tenant_id='tenant-a')
    by_key = {row['taskKey']: row for row in rows}
    assert by_key[key_ended]['phase'] == 'ended'
    assert by_key[key_delivered]['phase'] == 'delivered'
    assert by_key[key_active]['phase'] == 'active'
    assert by_key[key_unknown]['phase'] == 'unknown'
    assert by_key[key_ready]['phase'] == 'ready_to_dispatch'
    assert stalled == [key_ended, key_delivered, key_ready]
    assert key_active not in stalled and key_unknown not in stalled
    assert unverified == []
