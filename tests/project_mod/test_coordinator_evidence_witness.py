"""Version and identity boundaries of one synthetic board evidence read."""
from copy import deepcopy
from types import SimpleNamespace

import pytest

from lib.conversations.coordinator_evidence_witness import EvidenceWitness
from lib.conversations.coordinator_progress_evidence import _last_evidence

pytestmark = pytest.mark.unit


@pytest.fixture
def repository(monkeypatch):
    from lib.project_dispatch import segmented

    class FakeStore:
        def __init__(self, repo):
            self.repo = repo
            self.scope = {'user_id': repo.owner, 'project_path': repo.project}

        def get_many(self, identities):
            return {key: deepcopy(self.repo.documents.get(key)) for key in identities}

    monkeypatch.setattr(segmented, 'SegmentedDispatch', FakeStore)
    repo = SimpleNamespace(owner=7, project='/synthetic', documents={})
    repo.assignment_version = lambda identity: repo.documents.get(('assignments', identity), {}).get('version')
    return repo


def _document(version, value=None):
    return {'version': version, 'value': {'record': {'id': 'work', 'state': value}}}


def test_equal_value_aba_has_a_different_document_version(repository):
    key = ('assignments', 'work')
    old = _document(8, 'active')
    repository.documents[key] = deepcopy(old)
    witness = EvidenceWitness()
    witness.observe(repository, {key: old})
    witness.assignment_read('work', old['value']['record'], old['version'])
    assert witness.verify()
    # The document changed A -> B -> A while the request was in flight.
    repository.documents[key] = _document(10, 'active')
    assert not witness.verify()


def test_pre_read_version_detects_aba_for_history_or_blocker(repository):
    key = ('assignments', 'work')
    repository.documents[key] = _document(1, 'active')
    witness = EvidenceWitness()
    version = witness.before_assignment_read(repository, 'work')
    assert version == 1
    witness.assignment_read('work', repository.documents[key]['value']['record'], version)
    repository.documents[key] = _document(3, 'active')
    assert not witness.verify()


def test_missing_version_unavailable_and_cross_scope_are_not_witnesses(repository):
    key = ('assignments', 'work')
    witness = EvidenceWitness()
    assert not witness.before_assignment_read(repository, 'work')
    witness.observe(repository, {key: {'value': {'record': {'id': 'work'}}}})
    assert not witness.verify()
    witness = EvidenceWitness()
    witness.observe(repository, {key: _document(1)})
    other = SimpleNamespace(owner=8, project=repository.project, documents=repository.documents)
    witness.observe(other, {key: _document(1)})
    assert not witness.verify()
    witness = EvidenceWitness()
    witness.observe(repository, {key: _document(1)})
    other = SimpleNamespace(owner=7, project='/other-synthetic', documents=repository.documents)
    witness.observe(other, {key: _document(1)})
    assert not witness.verify()


@pytest.mark.parametrize('failure', ['raised', 'none', 'wrong_attempt', 'wrong_turn', 'wrong_conversation'])
def test_failed_or_unbound_attempt_never_uses_grant_creation(failure):
    association = {'attemptId': 'attempt', 'turnId': 'turn'}
    row = {'execution': association, 'grant': {'createdAt': 1234},
           'request': {'recipientId': 'recipient'}}
    attempt = {'attemptId': 'attempt', 'turnId': 'turn', 'conversationId': 'recipient',
               'createdAt': 999000}
    if failure == 'none':
        attempt = None
    elif failure.startswith('wrong_'):
        attempt[{'wrong_attempt': 'attemptId', 'wrong_turn': 'turnId',
                 'wrong_conversation': 'conversationId'}[failure]] = 'other'
    def get_attempt(_):
        if failure == 'raised':
            raise OSError('synthetic failure')
        return attempt
    repo = SimpleNamespace(owner=7, get_attempt=get_attempt, turn_get=lambda *a, **kw: None)
    assert _last_evidence(repo, row) is None


def test_queued_without_association_may_report_the_actual_dispatch_event():
    repo = SimpleNamespace(owner=7)
    row = {'execution': None, 'grant': {'createdAt': 1234}, 'request': {'recipientId': 'recipient'}}
    assert _last_evidence(repo, row) == 1_234_000
    row['execution'] = {'turnId': 'broken'}
    assert _last_evidence(repo, row) is None


def test_settlement_evidence_reads_each_kind_once(monkeypatch):
    from lib.project_dispatch.service import ProjectDispatchService

    reads = {'turns': [], 'attempts': [], 'workspaces': []}
    turn = {'turnId': 'turn', 'conversationId': 'worker', 'actor': 'assistant',
            'projectionRevision': 2, 'status': 'running', 'createdAt': 1000}
    attempt = {'attemptId': 'attempt', 'turnId': 'turn', 'conversationId': 'worker',
               'taskId': 'work', 'status': 'running'}
    workspace = {'task_id': 'work', 'user_id': 7, 'project_root': '/project',
                 'origin': {}}

    def get_turns(requests, *, user_id):
        reads['turns'].append((list(requests), user_id))
        return [turn for _ in requests]

    def get_attempts(attempts, *, user_id):
        reads['attempts'].append((list(attempts), user_id))
        return [attempt for _ in attempts]

    def find_workspaces(keys, *, user_id):
        reads['workspaces'].append((list(keys), user_id))
        return [workspace for _ in keys]

    monkeypatch.setattr('lib.turn_lifecycle.get_turns', get_turns)
    monkeypatch.setattr('lib.turn_lifecycle.get_attempts', get_attempts)
    monkeypatch.setattr('lib.integration_state_repository.find_workspaces', find_workspaces)
    repository = SimpleNamespace(workspace_get=None, batched_turn_reads=True,
                                 batched_attempt_reads=True, batched_workspace_reads=True)
    rows = [{'id': 'assignment', 'grant': {'owner': 7},
             'request': {'recipientId': 'worker', 'projectPath': '/project',
                         'profile': {'mode': 'project'}},
             'execution': {'turnId': 'turn', 'attemptId': 'attempt', 'taskId': 'work'}}]
    service = ProjectDispatchService(repository, commands=object())
    evidence = service.settlement_evidence(rows)

    assert reads['turns'] == [([('worker', 'turn', False, None)], 7)]
    assert reads['attempts'] == [(['attempt'], 7)]
    assert reads['workspaces'] == [([('/project', 'work')], 7)]
    assert evidence.bound_turn(7, ('worker', 'turn'), None) == (turn, (None, None))
    assert evidence.metadata_turn(7, 'worker', 'turn') == turn
    assert evidence.attempt(7, 'attempt') == attempt
    assert evidence.workspace_get('/project', 'work', user_id=7) == workspace

    repository.batched_turn_reads = False
    assert service.settlement_evidence(rows) is None


@pytest.mark.parametrize('visible', ['older_active', 'not_in_page', 'unknown', 'conflicting'])
def test_partial_or_unknown_evidence_never_proves_an_active_dispatch_idle(visible):
    from lib.conversations.coordinator_progress import _idle_evidence_inputs, idle_task_keys
    head = {'taskKeys': ['a' * 32], 'board': {'tasks': [{'title': 'Synthetic pending', 'status': 'pending',
        'blocker': {'kind': 'active_dispatch', 'assignmentId': 'older'}}]}}
    work = {'rows': [{'assignmentId': 'latest', 'phase': 'active'}]}
    projected = None
    if visible == 'older_active':
        work['additionalRequests'] = [{'rows': [{'assignmentId': 'older', 'phase': 'active'}]}]
    elif visible == 'unknown':
        projected = ([{'assignmentId': 'older', 'phase': 'unknown'}], [], [])
    elif visible == 'conflicting':
        work['additionalRequests'] = [{'rows': [{'assignmentId': 'older', 'phase': 'ended'}]}]
        projected = ([{'assignmentId': 'older', 'phase': 'active'}], [], [])
    running, phases = _idle_evidence_inputs(head, work, projected)
    assert idle_task_keys(head, running, phases) == []


def test_confirmed_ended_dispatch_may_be_idle():
    from lib.conversations.coordinator_progress import _idle_evidence_inputs, idle_task_keys
    head = {'taskKeys': ['a' * 32], 'board': {'tasks': [{'title': 'Synthetic pending', 'status': 'pending',
        'blocker': {'kind': 'active_dispatch', 'assignmentId': 'older'}}]}}
    work = {'rows': [], 'additionalRequests': [{'rows': [{'assignmentId': 'older', 'phase': 'ended'}]}]}
    running, phases = _idle_evidence_inputs(head, work, None)
    assert idle_task_keys(head, running, phases) == ['a' * 32]


def test_unadmitted_point_version_does_not_invalidate_an_unrelated_latest_row(repository):
    key, foreign = ('assignments', 'work'), ('assignments', 'foreign')
    original = _document(1, 'active')
    repository.documents[key] = deepcopy(original)
    repository.documents[foreign] = {'version': 4, 'value': {'record': {'id': 'foreign'}}}
    witness = EvidenceWitness()
    witness.observe(repository, {key: original})
    # A foreign-tenant row fails authorization after this temporary pin; the
    # caller never admits it by calling assignment_read.
    assert witness.before_assignment_read(repository, 'foreign') == 4
    repository.documents[foreign] = {'version': 5, 'value': {'record': {'id': 'foreign'}}}
    assert witness.verify()


@pytest.mark.parametrize('owner,project', [(8, '/synthetic'), (7, '/other-synthetic')])
def test_source_document_is_never_adopted_across_owner_or_project(repository, owner, project):
    """A caller cannot relabel another source's selected document as its own."""
    key = ('assignments', 'work')
    source = EvidenceWitness()
    source.observe(repository, {key: _document(4, 'active')})
    other = SimpleNamespace(owner=owner, project=project, documents={})
    other.assignment_version = lambda identity: None
    progress = EvidenceWitness(sources=(source,))
    assert progress.before_assignment_read(other, 'work') is None
    assert key not in progress.documents
    assert not progress.verify()


def test_selected_snapshot_is_a_copy_and_requires_the_matching_version(repository):
    key = ('assignments', 'work')
    source = EvidenceWitness()
    source.observe(repository, {key: _document(4, 'active')})
    progress = EvidenceWitness(sources=(source,))
    version = progress.before_assignment_read(repository, 'work')
    row = progress.assignment_snapshot('work', version)
    row['state'] = 'changed-only-in-the-copy'
    assert source.documents[key]['value']['record']['state'] == 'active'
    assert progress.assignment_snapshot('work', version + 1) is None
    assert not progress.valid


def test_snapshot_still_requires_the_callers_exact_tenant(repository):
    from lib.conversations.coordinator_progress_evidence import _linked_row
    key = ('assignments', 'work')
    document = {'version': 1, 'value': {'record': {'id': 'work',
        'request': {'projectPath': '/synthetic', 'coordinatorId': 'lead'},
        'grant': {'owner': 7, 'tenant': 'foreign', 'bindingRevision': 3}}}}
    source = EvidenceWitness()
    source.observe(repository, {key: document})
    progress = EvidenceWitness(sources=(source,))
    scope = {'coordinatorId': 'lead', 'bindingRevision': 3}
    assert _linked_row(repository, 7, '/synthetic', scope, 'work', 'tenant-a', witness=progress) is None
