"""Regression specifications for versioned Coordinator board evidence."""
import pytest

from tests.storage.test_coordinator_board_work_evidence import (
    evidence, _shared_assignment, synthetic_authority_owner,
    segmented_runtime, runtime, base_runtime, context,
)

__all__ = ('evidence', 'synthetic_authority_owner', 'segmented_runtime', 'runtime', 'base_runtime', 'context')
pytest_plugins = ('tests.support.semantic_authorities',)
pytestmark = [pytest.mark.api, pytest.mark.parametrize('semantic_authority', ['sqlite', 'native'], indirect=True)]


def test_failed_attempt_is_not_replaced_by_grant_time_or_shared(evidence, monkeypatch):
    from lib.conversations import coordinator_progress_evidence as module
    from lib.storage.errors import StorageError
    r, progress, _, assignment = _shared_assignment(evidence)
    original = module._last_evidence
    calls = []

    def first_attempt_fails(repository, row):
        calls.append(row['id'])
        if len(calls) != 1:
            return original(repository, row)
        previous = repository.get_attempt
        def unavailable(_):
            raise StorageError('database_unavailable', 'synthetic unavailable')
        repository.get_attempt = unavailable
        try:
            return original(repository, row)
        finally:
            repository.get_attempt = previous

    monkeypatch.setattr(module, '_last_evidence', first_attempt_fails)
    state = progress.read(principal=r.c.principal)
    rows = state['progressEvidence']
    assert 'lastEvidenceAt' not in rows[0]
    assert len(calls) >= 2
    assert all(row['assignmentId'] == assignment['id'] for row in rows)


@pytest.mark.parametrize('count', [1, 3])
def test_revocation_between_work_and_progress_is_not_returned_active(evidence, monkeypatch, count):
    from lib.conversations import coordinator_progress_evidence as module
    r, progress, _, assignment = _shared_assignment(evidence, count=count)
    original = module.read_progress_evidence
    fired = []

    def revoke_then_read(*args, **kwargs):
        fired.append(True)
        r.c.repo.revoke(assignment['id'], expected_revision=assignment['grant']['revision'])
        return original(*args, **kwargs)

    monkeypatch.setattr(module, 'read_progress_evidence', revoke_then_read)
    state = progress.read(principal=r.c.principal)
    from lib.conversations.coordinator_work_evidence import unknown_evidence
    assert fired and state['workEvidence'] == unknown_evidence()
    assert len(state['progressEvidence']) == count
    assert all(row['phase'] == 'unknown' and 'conversationId' not in row and 'lastEvidenceAt' not in row
               for row in state['progressEvidence'])
    assert 'idleTaskKeys' not in state


def test_revocation_after_progress_but_before_final_witness_is_unknown(evidence, monkeypatch):
    from lib.conversations import coordinator_progress_evidence as module
    from lib.conversations.coordinator_work_evidence import unknown_evidence
    r, progress, _, assignment = _shared_assignment(evidence)
    original = module.read_progress_evidence

    def read_then_revoke(*args, **kwargs):
        projection = original(*args, **kwargs)
        r.c.repo.revoke(assignment['id'], expected_revision=assignment['grant']['revision'])
        return projection

    monkeypatch.setattr(module, 'read_progress_evidence', read_then_revoke)
    state = progress.read(principal=r.c.principal)
    assert state['workEvidence'] == unknown_evidence()
    assert all(row['phase'] == 'unknown' and 'conversationId' not in row for row in state['progressEvidence'])
    assert 'idleTaskKeys' not in state


def test_assignment_value_aba_changes_real_version_and_fails_closed(evidence, monkeypatch):
    from lib.conversations import coordinator_progress_evidence as module
    from lib.conversations.coordinator_work_evidence import unknown_evidence
    r, progress, _, assignment = _shared_assignment(evidence)
    original = module.read_progress_evidence
    before = r.c.repo.read_point(assignment['id'])
    version_before = r.c.repo.assignment_version(assignment['id'])
    observed = []

    def aba_then_read(*args, **kwargs):
        def set_temporary(row):
            row['toolReservations'] = {'rootTaskId': 'synthetic-root', 'accountNonce': 'a' * 32, 'count': 0}
        def restore(row):
            row.pop('toolReservations', None)
        r.c.repo.mutate(assignment['id'], set_temporary)
        r.c.repo.mutate(assignment['id'], restore)
        observed.append((r.c.repo.read_point(assignment['id']), r.c.repo.assignment_version(assignment['id'])))
        return original(*args, **kwargs)

    monkeypatch.setattr(module, 'read_progress_evidence', aba_then_read)
    state = progress.read(principal=r.c.principal)
    assert observed[0][0] == before
    assert observed[0][1] > version_before
    assert state['workEvidence'] == unknown_evidence()
    assert all(row['phase'] == 'unknown' and 'conversationId' not in row for row in state['progressEvidence'])


def test_unknown_blocker_never_inherits_another_assignment_conversation(evidence, monkeypatch):
    from lib.storage.errors import StorageError
    from tests.storage.test_coordinator_board_work_evidence import _delegate
    r, progress, keys, assignment = _shared_assignment(evidence)
    r.args['board_task_keys'] = [keys[1]]
    other = _delegate(r, 'synthetic-other-blocker')
    scope = {'owner': 7, 'projectPath': '/project', 'coordinatorId': 'coordinator', 'bindingRevision': 1}
    progress.dispatch = lambda _: {**other, 'execution': {**other['execution'], 'status': 'running'}}
    progress.publish(scope, {'changes': [{'title': 'Shared outcome 0',
        'blocker': {'kind': 'active_dispatch', 'assignmentId': other['id']}}]})
    repository_class = type(r.c.repo)
    original = repository_class.read_point
    def unavailable(repository, identity):
        if identity == other['id']:
            raise StorageError('database_unavailable', 'synthetic unavailable')
        return original(repository, identity)
    monkeypatch.setattr(repository_class, 'read_point', unavailable)
    # Exercise the miss/failure path even when another visible task has a
    # validated snapshot of the blocker assignment in this same response.
    from lib.conversations.coordinator_evidence_witness import EvidenceWitness
    original_snapshot = EvidenceWitness.assignment_snapshot
    def unavailable_snapshot(witness, identity, version):
        if identity == other['id']:
            return None
        return original_snapshot(witness, identity, version)
    monkeypatch.setattr(EvidenceWitness, 'assignment_snapshot', unavailable_snapshot)
    state = progress.read(principal=r.c.principal)
    work = next(row for row in state['workEvidence']['rows'] if row['assignmentId'] == assignment['id'])
    row = next(row for row in state['progressEvidence'] if row['taskKey'] == keys[0])
    assert work['conversationId'] == assignment['request']['recipientId']
    assert row['assignmentId'] == other['id']
    assert row['phase'] == 'unknown' and 'conversationId' not in row and 'lastEvidenceAt' not in row


def test_new_assignment_during_projection_invalidates_the_head_witness(evidence, monkeypatch):
    from lib.conversations import coordinator_progress_evidence as module
    from lib.conversations.coordinator_work_evidence import unknown_evidence
    from tests.storage.test_coordinator_board_work_evidence import _delegate
    r, progress, _, _ = _shared_assignment(evidence)
    original = module.read_progress_evidence

    def create_then_read(*args, **kwargs):
        _delegate(r, 'synthetic-new-head')
        return original(*args, **kwargs)

    monkeypatch.setattr(module, 'read_progress_evidence', create_then_read)
    state = progress.read(principal=r.c.principal)
    assert state['workEvidence'] == unknown_evidence()
    assert 'idleTaskKeys' not in state


def test_older_request_revoked_during_later_progress_never_stays_active(evidence, monkeypatch):
    from lib.conversations import coordinator_progress_evidence as module
    from tests.project_mod.test_coordinator_request_budget import bind
    from tests.storage.test_coordinator_board_work_evidence import _delegate
    r, progress, _, keys = evidence
    old_budget = bind(r)
    old = _delegate(r, 'synthetic-older')
    r.c.turn = {**r.c.turn, 'turnId': 'second-human'}
    r.turns['second-human'] = r.c.turn
    r.turns['second-coordinator'] = {**r.turns['coordinator-turn'],
        'turnId': 'second-coordinator', 'parentTurnId': 'second-human'}
    r.attempts['second-attempt'] = {**r.attempts['coordinator-attempt'],
        'attemptId': 'second-attempt', 'turnId': 'second-coordinator', 'taskId': 'second-task'}
    r.task.update(id='second-task', _turnId='second-coordinator', _attemptId='second-attempt')
    r.task.pop('_coordinatorRequestBudget', None)
    r.task.pop('_executionBudget', None)
    assert bind(r)['id'] != old_budget['id']
    r.args['board_task_keys'] = [keys[1]]
    _delegate(r, 'synthetic-newer')
    before = progress.read(principal=r.c.principal)
    assert before['workEvidence']['additionalRequests'][0]['rows'][0]['phase'] == 'active'
    original = module.read_progress_evidence

    def revoke_then_read(*args, **kwargs):
        r.c.repo.revoke(old['id'], expected_revision=old['grant']['revision'])
        return original(*args, **kwargs)

    monkeypatch.setattr(module, 'read_progress_evidence', revoke_then_read)
    state = progress.read(principal=r.c.principal)
    assert state['workEvidence']['requestId'] is not None
    assert 'additionalRequests' not in state['workEvidence']
    old_row = next(row for row in state['progressEvidence'] if row.get('assignmentId') == old['id'])
    assert old_row['phase'] == 'unknown' and 'conversationId' not in old_row
    assert 'idleTaskKeys' not in state


@pytest.mark.parametrize('count', [1, 3])
def test_attempt_transition_between_projections_does_not_publish_conflicting_phases(evidence, monkeypatch, count):
    from lib.conversations import coordinator_progress_evidence as module
    r, progress, _, assignment = _shared_assignment(evidence, count=count)
    original = module.read_progress_evidence

    def finish_then_read(*args, **kwargs):
        r.attempts[assignment['execution']['attemptId']]['status'] = 'completed'
        return original(*args, **kwargs)

    monkeypatch.setattr(module, 'read_progress_evidence', finish_then_read)
    state = progress.read(principal=r.c.principal)
    assert state['workEvidence']['rows'][0]['phase'] == 'unknown'
    assert all(row['phase'] == 'unknown' and 'lastEvidenceAt' not in row for row in state['progressEvidence'])
    assert 'idleTaskKeys' not in state


def test_legacy_head_without_task_keys_keeps_explicit_worker_links(evidence):
    from copy import deepcopy
    from lib.conversations.coordinator_progress import POLICY, board_task_keys
    from tests.project_mod.test_coordinator_request_budget import bind
    from tests.storage.test_coordinator_board_work_evidence import _delegate
    r, progress, _, keys = evidence
    row = progress._head()
    legacy = deepcopy(row['value'])
    legacy.pop('taskKeys')
    assert board_task_keys(legacy) == keys
    progress.client(write=True).command('record.put', {
        'namespace': POLICY['namespace'], 'key': progress.key, 'value': legacy,
        'expected_version': row['version'],
    }, 'synthetic-legacy-head')
    bind(r)
    assignment = _delegate(r, 'synthetic-legacy-linked')
    state = progress.read(principal=r.c.principal)
    assert [item['assignmentId'] for item in state['workEvidence']['rows']] == [assignment['id']]
    assert state['workEvidence']['rows'][0]['taskKeys'] == [keys[0]]


@pytest.mark.parametrize('layout', ['shared', 'distinct'])
def test_progress_reuses_validated_work_documents_with_final_fence(evidence, monkeypatch, layout):
    """Rows already validated for this read need no duplicate point hydration."""
    from tests.project_mod.test_coordinator_request_budget import bind
    from tests.storage.test_coordinator_board_work_evidence import _delegate

    r, progress, scope, _ = evidence
    bind(r)
    progress.publish(scope, {'summary': 'synthetic', 'tasks': [
        {'title': f'Outcome {index}', 'status': 'in_progress'} for index in range(3)]})
    keys = progress.read_for_coordinator(scope)['taskKeys']
    groups = [keys] if layout == 'shared' else [[key] for key in keys]
    for index, group in enumerate(groups):
        r.args['board_task_keys'] = group
        _delegate(r, f'fixture-{index}')
    calls = []
    repository_class = type(r.c.repo)
    original = repository_class.read_point

    def counted(repository, identity):
        calls.append(identity)
        return original(repository, identity)

    monkeypatch.setattr(repository_class, 'read_point', counted)
    state = progress.read(principal=r.c.principal)
    assert len(state['progressEvidence']) == len(keys)
    assert all(row['phase'] == 'active' for row in state['progressEvidence'])
    assert calls == []  # a final versioned storage fence still checks every admitted document
