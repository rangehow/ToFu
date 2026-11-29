"""Positive board evidence through the ordinary segmented SQL repository."""
import pytest

from lib.conversations.coordinator_progress import CoordinatorTaskProgress, validate_progress
from lib.conversations.coordinator_work_evidence import unknown_evidence
from lib.project_dispatch.repository import ProjectDispatchRepository
from lib.project_dispatch.segmented import SegmentedDispatch
from lib.project_dispatch.service import ProjectDispatchService
from tests.storage.test_coordinator_segmented_allowance import (
    segmented_runtime, runtime, base_runtime, context)
from tests.project_mod.test_coordinator_request_budget import bind

__all__ = ('segmented_runtime', 'runtime', 'base_runtime', 'context')
pytest_plugins = ('tests.support.semantic_authorities',)
pytestmark = [pytest.mark.api, pytest.mark.parametrize('semantic_authority', ['sqlite', 'native'], indirect=True)]


@pytest.fixture(autouse=True)
def synthetic_authority_owner(request, monkeypatch):
    """Match the disposable native server's owner to this synthetic fixture."""
    if getattr(request.node, 'callspec', None) and request.node.callspec.params.get('semantic_authority') == 'native':
        from scripts import tofudb_perf_compare
        monkeypatch.setattr(tofudb_perf_compare, '_OWNER_ID', 7)


@pytest.fixture
def evidence(segmented_runtime, monkeypatch):
    r = segmented_runtime
    progress = CoordinatorTaskProgress(7, '/project', client=r.c.repo.client,
        bindings=r.c.binding, notify=lambda: None, arm=lambda: None)
    scope = {'owner': 7, 'projectPath': '/project', 'coordinatorId': 'coordinator', 'bindingRevision': 1}
    progress.publish(scope, {'summary': 'Work', 'tasks': [
        {'title': 'First outcome', 'status': 'in_progress'},
        {'title': 'Second outcome', 'status': 'pending',
         'blocker': {'kind': 'next_action', 'action': 'Begin the second outcome'}}]})
    keys = progress._head()['value']['taskKeys']
    # Keep command-side fixture ports, but construct the read's real repository
    # and real service; only external Turn/Attempt reads are synthetic.
    monkeypatch.setattr('lib.project_dispatch.repository.ProjectDispatchRepository',
        lambda owner, project, **kwargs: ProjectDispatchRepository(
            owner, project, conversations=r.c.conversations, **kwargs) if kwargs else r.c.repo)
    monkeypatch.setattr('lib.project_dispatch.service.ProjectDispatchService', ProjectDispatchService)
    monkeypatch.setattr('lib.turn_lifecycle.get_attempt', r.c.repo.attempt_get)
    monkeypatch.setattr(ProjectDispatchRepository, 'get_workspace', lambda *args, **kwargs: None)
    r.args['board_task_keys'] = [keys[0]]
    return r, progress, scope, keys


def _delegate(r, identity):
    outcome = r.call('delegate_project_work', **{**r.args, 'idempotency_key': identity})
    assert outcome.get('dispatch') == 'accepted', outcome
    row = r.c.repo.read(outcome['assignment_id'])
    attempt = r.attempts[row['execution']['attemptId']]
    attempt.setdefault('startedAt', 1_700_000_000_000)
    return row


def test_assignment_point_rows_share_one_storage_exchange(evidence, monkeypatch):
    from lib.storage import port
    r, _, _, _ = evidence
    first = _delegate(r, 'point-one')
    second = _delegate(r, 'point-two')
    batches = []
    original = port.query_many

    def many(client, requests, **kwargs):
        requests = list(requests)
        batches.append(requests)
        return original(client, requests, **kwargs)

    monkeypatch.setattr(port, 'query_many', many)
    rows = r.c.repo.read_points([first['id'], second['id'], 'missing-assignment'])
    assert {ident: row[0]['id'] if row else None for ident, row in rows.items()} == {
        first['id']: first['id'], second['id']: second['id'], 'missing-assignment': None}
    assignment_batches = [batch for batch in batches if batch and all(
        operation == 'project.dispatch.get' and payload.get('collection') == 'assignments'
        for operation, payload in batch)]
    assert len(assignment_batches) == 1
    assert len(assignment_batches[0]) == 3


def test_latest_request_preserved_with_separate_positive_previous_request(evidence, monkeypatch):
    r, progress, _, keys = evidence
    def forbidden(*args, **kwargs):
        pytest.fail('board evidence enumerated history or legacy storage')
    old = bind(r)
    previous = _delegate(r, 'previous')
    monkeypatch.setattr(SegmentedDispatch, '_legacy', forbidden)
    for name in ('history_page', 'list', 'discover'):
        monkeypatch.setattr(ProjectDispatchRepository, name, forbidden)
    assert progress.read(principal=r.c.principal)['workEvidence']['rows'][0]['phase'] == 'active'
    # A second accepted owner request starts while the previous Worker runs.
    r.c.turn = {**r.c.turn, 'turnId': 'second-human'}
    r.turns['second-human'] = r.c.turn
    r.turns['second-coordinator'] = {**r.turns['coordinator-turn'],
        'turnId': 'second-coordinator', 'parentTurnId': 'second-human'}
    r.attempts['second-attempt'] = {**r.attempts['coordinator-attempt'],
        'attemptId': 'second-attempt', 'turnId': 'second-coordinator', 'taskId': 'second-task'}
    r.task.update(id='second-task', _turnId='second-coordinator', _attemptId='second-attempt')
    r.task.pop('_coordinatorRequestBudget', None)
    r.task.pop('_executionBudget', None)
    latest = bind(r)
    assert latest['id'] != old['id']
    current = _delegate(r, 'current')
    state = progress.read(principal=r.c.principal)
    additional = state['workEvidence'].pop('additionalRequests')
    assert additional == [{'requestId': old['id'], 'sourceTurnId': old['authorizationSource']['turnId'],
        'rows': [{'assignmentId': previous['id'], 'conversationId': previous['request']['recipientId'],
                  'taskKeys': [keys[0]], 'phase': 'active'}]}]
    assert state['workEvidence'] == {'scope': 'latest_request', 'coverage': 'unknown',
        'requestId': latest['id'], 'sourceTurnId': 'second-human', 'rows': [
            {'assignmentId': current['id'], 'conversationId': current['request']['recipientId'],
             'taskKeys': [keys[0]], 'phase': 'active'}]}
    assert r.attempts[previous['execution']['attemptId']]['status'] == 'running'
    validate_progress(state, 'progressState')


def test_live_result_review_and_stale_revision(evidence):
    r, progress, _, _ = evidence
    bind(r)
    row = _delegate(r, 'review')
    association = row['execution']
    r.attempts[association['attemptId']]['status'] = 'completed'
    assert progress.read(principal=r.c.principal)['workEvidence']['rows'][0]['phase'] == 'awaiting_review'
    r.c.repo.record_review(row['id'], 'accept', 'Verified', 1, row['grant']['revision'])
    assert progress.read(principal=r.c.principal)['workEvidence']['rows'][0]['phase'] == 'unknown'  # no delivery receipt
    r.turns[association['turnId']]['projectionRevision'] = 2
    assert progress.read(principal=r.c.principal)['workEvidence']['rows'][0]['phase'] == 'unknown'


def test_omitted_keys_and_retired_binding_are_not_ownership_evidence(evidence):
    r, progress, scope, _ = evidence
    bind(r)
    _delegate(r, 'linked')
    progress.publish(scope, {'summary': 'Replaced', 'tasks': [{'title': 'Other outcome', 'status': 'pending',
        'blocker': {'kind': 'next_action', 'action': 'Begin the other outcome'}}]})
    assert progress.read(principal=r.c.principal)['workEvidence']['rows'] == []
    r.c.binding.value['revision'] = 2
    assert progress.read(principal=r.c.principal)['workEvidence'] == unknown_evidence()


@pytest.mark.parametrize('phase', [None, 'copying', 'copied'])
def test_not_ready_never_loads_legacy_or_enumerates(evidence, monkeypatch, phase):
    r, progress, _, _ = evidence
    def head(store):
        return None if phase is None else {'value': {'state': {'phase': phase}}}
    monkeypatch.setattr(SegmentedDispatch, 'head', head)
    def forbidden(*args, **kwargs):
        pytest.fail('non-ready evidence attempted a cohort or legacy load')
    monkeypatch.setattr(ProjectDispatchRepository, '_load', forbidden)
    assert progress.read(principal=r.c.principal)['workEvidence'] == unknown_evidence()


@pytest.mark.parametrize('change', ['binding', 'board'])
def test_post_read_fences_concurrent_changes(evidence, monkeypatch, change):
    r, progress, scope, _ = evidence
    bind(r)
    _delegate(r, 'racing')
    original = ProjectDispatchService._view
    def view(service, *args, **kwargs):
        result = original(service, *args, **kwargs)
        if change == 'binding':
            r.c.binding.value['revision'] += 1
        else:
            progress.publish(scope, {'summary': 'Changed during read', 'tasks': []})
        return result
    monkeypatch.setattr(ProjectDispatchService, '_view', view)
    assert progress.read(principal=r.c.principal)['workEvidence'] == unknown_evidence()


@pytest.mark.parametrize('missing', ['turn', 'attempt'])
def test_missing_bound_execution_receipt_is_unknown_not_queued(evidence, missing):
    r, progress, _, _ = evidence
    bind(r)
    row = _delegate(r, 'missing')
    if missing == 'turn':
        r.turns.pop(row['execution']['turnId'])
    else:
        r.attempts.pop(row['execution']['attemptId'])
    assert progress.read(principal=r.c.principal)['workEvidence']['rows'][0]['phase'] == 'unknown'


@pytest.mark.parametrize('access', ['absent', 'conversations', 'foreign_owner', 'foreign_tenant', 'system'])
def test_evidence_preserves_dispatch_access(evidence, monkeypatch, access):
    from dataclasses import replace
    r, progress, _, _ = evidence
    bind(r)
    _delegate(r, 'private')
    principal = r.c.principal
    if access == 'absent':
        principal = None
    elif access == 'conversations':
        principal = replace(principal, scopes=frozenset({'conversations'}))
    elif access == 'foreign_owner':
        principal = replace(principal, owner_user_id=8)
    elif access == 'foreign_tenant':
        principal = replace(principal, tenant_id='other')
    else:
        principal = replace(principal, kind='system')
    def forbidden(*args, **kwargs):
        pytest.fail('unauthorized principal hydrated a Worker receipt')
    monkeypatch.setattr(ProjectDispatchService, '_view', forbidden)
    result = progress.read(principal=principal)
    assert result['board'] is not None
    assert result['workEvidence'] == unknown_evidence()


@pytest.mark.parametrize('status, expected', [('working', 'awaiting_delivery'),
    ('pending', 'awaiting_delivery'), ('blocked', 'held'), ('failed', 'held'),
    ('preserved', 'held'), ('delivered', 'delivered')])
@pytest.mark.parametrize('receipt_checkpoint', ['exact', 'missing', 'empty', 'conflict'])
@pytest.mark.parametrize('workspace_checkpoint', ['pinned', 'newer'])
def test_exact_workspace_receipts_drive_delivery_phase(evidence, monkeypatch, status, expected,
                                                      receipt_checkpoint, workspace_checkpoint):
    from lib.project_dispatch.admission import KEY
    r, progress, _, _ = evidence
    bind(r)
    row = _delegate(r, 'delivery')
    association = row['execution']
    attempt = r.attempts[association['attemptId']]
    attempt['status'] = 'completed'
    r.c.repo.record_review(row['id'], 'accept', 'Verified', 1, row['grant']['revision'])
    checkpoint = 'c' * 40
    def publication(value):
        stored = next(item for item in value['assignments'] if item['id'] == row['id'])
        stored['publication'] = {'resultRevision': 1, 'grantRevision': row['grant']['revision'],
            'checkpointSha': checkpoint, 'subject': 'coordinator:' + row['request']['delegation']['taskId'],
            'requestedAt': r.c.repo.clock()}
    r.c.repo._change(publication, selected=r.c.repo._point_selection(row['id']))
    workspace = {'user_id': 7, 'project_root': '/project',
        'task_id': association.get('taskId') or attempt['taskId'],
        'origin': {KEY: r.c.repo.admission(row['id']),
                   'delivery': {'state': status, 'checkpointSha': checkpoint}}}
    workspace['checkpoint_sha'] = checkpoint if workspace_checkpoint == 'pinned' else 'e' * 40
    if receipt_checkpoint == 'missing':
        workspace['origin']['delivery'].pop('checkpointSha')
    elif receipt_checkpoint == 'empty':
        workspace['origin']['delivery']['checkpointSha'] = ''
    elif receipt_checkpoint == 'conflict':
        workspace['origin']['delivery']['checkpointSha'] = 'd' * 40
    if status == 'blocked':
        workspace['origin']['delivery']['reason'] = 'project_publication_authority_missing'
    if status == 'delivered':
        workspace['origin']['delivery'].update(targetSha='a' * 40)
    monkeypatch.setattr(ProjectDispatchRepository, 'get_workspace', lambda *a, **kw: workspace)
    def forbidden(*args, **kwargs):
        pytest.fail('passive board read performed live publication validation, a mutation or a command')
    monkeypatch.setattr('lib.project_dispatch.publication._publication_verdict', forbidden)
    monkeypatch.setattr(ProjectDispatchRepository, 'mutate', forbidden)
    monkeypatch.setattr(r.c.repo.client(), 'command', forbidden)
    monkeypatch.setattr('subprocess.Popen', forbidden)
    view = ProjectDispatchService(ProjectDispatchRepository(7, '/project', client=r.c.repo.client,
        conversations=r.c.conversations, binding_repository=r.c.binding))._view(r.c.repo.read(row['id']),
            settlement_only=True, diagnostic_receipts=True)
    assert view['delivery'] is not None, view
    assert progress.read(principal=r.c.principal)['workEvidence']['rows'][0]['phase'] == (
        expected if receipt_checkpoint == 'exact' else 'unknown')
    r.turns[association['turnId']]['projectionRevision'] = 2
    assert progress.read(principal=r.c.principal)['workEvidence']['rows'][0]['phase'] == 'unknown'
    r.turns[association['turnId']]['projectionRevision'] = 1
    workspace['origin'][KEY]['assignmentId'] = 'another-assignment'
    assert progress.read(principal=r.c.principal)['workEvidence']['rows'][0]['phase'] == 'unknown'


@pytest.mark.parametrize('count', [1, 65, 193])
def test_receipt_hydration_is_one_admission_ordered_storage_batch(evidence, monkeypatch, count):
    from lib.storage.generated_project_dispatch_contract import SPEC
    r, progress, _, _ = evidence
    bind(r)
    from copy import deepcopy
    from lib.storage import port
    template = _delegate(r, 'batch-template')
    rows = [template]
    for start in range(1, count, 16):
        additions = []
        for index in range(start, min(start + 16, count)):
            row = deepcopy(template)
            row['id'] = f'bounded-page-{index}'
            additions.append(row)
        r.c.repo._change(lambda value: value['assignments'].extend(additions),
            selected=r.c.repo._selection(budgets=[template['request']['delegation']['policy']['requestBudgetId']],
                cohort=False, dependencies=False, include_policy=False))
        rows.extend(additions)
    reads, batches = [], []
    client = r.c.repo.client()
    original_query, original_many = client.query, port.query_many
    def query(operation, payload, **kwargs):
        reads.append((operation, payload))
        return original_query(operation, payload, **kwargs)
    def query_many(client, requests, **kwargs):
        if len(requests) > 1:
            reads.extend(requests)
        batches.append(list(requests))
        return original_many(client, requests, **kwargs)
    monkeypatch.setattr(client, 'query', query)
    monkeypatch.setattr(port, 'query_many', query_many)
    def forbidden(*args, **kwargs):
        pytest.fail('board attempted legacy enumeration or mutation')
    monkeypatch.setattr(SegmentedDispatch, '_legacy', forbidden)
    monkeypatch.setattr(ProjectDispatchRepository, '_load', forbidden)
    monkeypatch.setattr(ProjectDispatchRepository, 'mutate', forbidden)
    # This test measures the latest-request workEvidence batch, not the
    # independently specified progressEvidence point-read projection.
    monkeypatch.setattr('lib.conversations.coordinator_progress_evidence.read_progress_evidence',
                        lambda *args, **kwargs: ([], [], []))
    observed = []
    original = ProjectDispatchService._view
    def view(service, row, **kwargs):
        evidence = kwargs.pop('evidence', None)
        assert kwargs == {'settlement_only': True, 'diagnostic_receipts': True}
        observed.append(row['id'])
        return original(service, row, evidence=evidence)

    monkeypatch.setattr(ProjectDispatchService, '_view', view)
    result = progress.read(principal=r.c.principal)['workEvidence']
    eligible = rows[:SPEC['limits']['pageRows']]
    assert observed == [row['id'] for row in eligible]
    lists = [payload for operation, payload in reads if operation == 'project.dispatch.list']
    assert len(lists) == 2
    assert lists[1] == {'user_id': 7, 'project_path': '/project', 'collection': 'indexes',
        'prefix': 'assignments:order:', 'after_key': '', 'reverse': True, 'limit': SPEC['limits']['pageRows']}
    assert lists[0]['collection'] == 'indexes'
    assert lists[0]['prefix'].startswith('assignments:budget:')
    assert lists[0]['after_key'] == '' and lists[0]['limit'] == SPEC['limits']['pageRows']
    budget_gets = [payload for operation, payload in reads
        if operation == 'project.dispatch.get' and payload['collection'] == 'requests']
    assert len(budget_gets) == 2  # admission plus the final version witness
    head_gets = [payload for operation, payload in reads
        if operation == 'project.dispatch.get' and payload['collection'] == 'head']
    assert len(head_gets) == 3  # initial, post-assembly and final batched witness
    assignment_gets = [payload for operation, payload in reads
        if operation == 'project.dispatch.get' and payload['collection'] == 'assignments']
    from lib.project_dispatch.segmented import key
    newest = list(reversed(rows[-SPEC['limits']['pageRows']:]))
    first_reads = len(eligible) + len(newest)
    assert [payload['id'] for payload in assignment_gets[:first_reads]] == [
        key(row['id']) for row in eligible + newest]
    assert {payload['id'] for payload in assignment_gets[first_reads:]} == {key(row['id']) for row in eligible}
    assignment_batches = [batch for batch in batches if any(
        payload.get('collection') == 'assignments' for _, payload in batch)]
    assert len(assignment_batches) == 3
    assert len(assignment_batches[0]) == len(eligible)
    assert len(assignment_batches[1]) == len(newest)
    assert len(assignment_batches[2]) == len(eligible) + 2  # assignments, request and head
    assert [row['assignmentId'] for row in result['rows']] == observed
    assert result['coverage'] == 'unknown'


@pytest.mark.parametrize('legacy_field', ['boardTaskKeys', 'bindingRevision'])
def test_unlinked_or_epochless_historical_rows_never_project_positive_links(evidence, legacy_field, monkeypatch):
    r, progress, _, _ = evidence
    bind(r)
    if legacy_field == 'boardTaskKeys':
        r.args.pop('board_task_keys')
        # Simulate the earlier no-board producer without mutating the immutable
        # request after admission. Current default delegation reserves a key.
        monkeypatch.setattr('lib.conversations.coordinator_progress.delegation_board_task',
                            lambda *args, **kwargs: None)
    row = _delegate(r, 'historical')
    if legacy_field == 'boardTaskKeys':
        assert 'boardTaskKeys' not in row['request']
        assert progress.read(principal=r.c.principal)['workEvidence']['rows'] == []
        return
    def historical(value):
        stored = next(item for item in value['assignments'] if item['id'] == row['id'])
        stored['grant'].pop('bindingRevision')
    r.c.repo._change(historical, selected=r.c.repo._point_selection(row['id']))
    assert progress.read(principal=r.c.principal)['workEvidence']['rows'] == []


def test_request_accepted_during_hydration_retires_latest_request_evidence(evidence, monkeypatch):
    r, progress, _, _ = evidence
    bind(r)
    _delegate(r, 'first-request')
    original = ProjectDispatchService._view
    def view(service, *args, **kwargs):
        result = original(service, *args, **kwargs)
        r.c.turn = {**r.c.turn, 'turnId': 'concurrent-human'}
        r.turns['concurrent-human'] = r.c.turn
        r.turns['concurrent-coordinator'] = {**r.turns['coordinator-turn'],
            'turnId': 'concurrent-coordinator', 'parentTurnId': 'concurrent-human'}
        r.attempts['concurrent-attempt'] = {**r.attempts['coordinator-attempt'],
            'attemptId': 'concurrent-attempt', 'turnId': 'concurrent-coordinator', 'taskId': 'concurrent-task'}
        r.task.update(id='concurrent-task', _turnId='concurrent-coordinator', _attemptId='concurrent-attempt')
        r.task.pop('_coordinatorRequestBudget', None)
        r.task.pop('_executionBudget', None)
        bind(r)
        return result
    monkeypatch.setattr(ProjectDispatchService, '_view', view)
    assert progress.read(principal=r.c.principal)['workEvidence'] == unknown_evidence()


@pytest.mark.parametrize('missing', ['publication', 'result', 'grant', 'checkpoint'])
def test_delivered_projection_requires_exact_current_publication_pins(missing, semantic_authority):
    from lib.conversations.coordinator_work_evidence import _phase
    view = {'execution': {'status': 'completed', 'resultRevision': 2},
        'review': {'decision': 'accept', 'resultRevision': 2}, 'revoked': False,
        'grantRevision': 3, 'canonicalDelivery': True,
        'delivery': {'status': 'delivered', 'checkpointSha': 'current'},
        'publication': {'resultRevision': 2, 'grantRevision': 3, 'checkpointSha': 'current'}}
    assert _phase(view) == 'delivered'
    if missing == 'publication':
        view['publication'] = None
    else:
        field = {'result': 'resultRevision', 'grant': 'grantRevision', 'checkpoint': 'checkpointSha'}[missing]
        view['publication'][field] = 'old'
    assert _phase(view) == 'unknown'


@pytest.mark.parametrize('corruption', ['sequence', 'request', 'schema'])
def test_bounded_page_rejects_invalid_indexed_documents(evidence, monkeypatch, corruption):
    from copy import deepcopy
    r, progress, _, _ = evidence
    bind(r)
    row = _delegate(r, 'invalid-indexed-document')
    original = SegmentedDispatch.get_many
    def get_many(store, documents):
        answers = original(store, documents)
        for (field, ident), answer in answers.items():
            if field != 'assignments' or ident != row['id']:
                continue
            answer = deepcopy(answer)
            answers[field, ident] = answer
            if corruption == 'sequence':
                answer['value']['sequence'] += 1
            elif corruption == 'request':
                answer['value']['record']['request']['delegation']['policy']['requestBudgetId'] = 'another-request'
            else:
                answer['value']['record']['execution'] = {'turnId': 42}
        return answers
    monkeypatch.setattr(SegmentedDispatch, 'get_many', get_many)
    assert progress.read(principal=r.c.principal)['workEvidence'] == unknown_evidence()


def test_linked_progress_evidence_never_hydrates_a_foreign_tenant(evidence):
    """The board link is descriptive, not permission to read a Worker's receipt."""
    from dataclasses import replace
    r, progress, scope, keys = evidence
    bind(r)
    row = _delegate(r, 'tenant-fence')
    progress.dispatch = lambda _: {**row, 'execution': {**row['execution'], 'status': 'running'}}
    progress.publish(scope, {'changes': [{'title': 'First outcome',
        'blocker': {'kind': 'active_dispatch', 'assignmentId': row['id']}}]})
    foreign = replace(r.c.principal, tenant_id='a-different-tenant')
    state = progress.read(principal=foreign)
    link = next(item for item in state['progressEvidence'] if item['taskKey'] == keys[0])
    assert link['assignmentId'] == row['id']
    assert link['phase'] == 'unknown'
    assert 'conversationId' not in link and 'lastEvidenceAt' not in link
    assert state['workEvidence'] == unknown_evidence()


def _shared_assignment(evidence, count=3):
    r, progress, scope, _ = evidence
    bind(r)
    progress.publish(scope, {'summary': 'Shared work', 'tasks': [
        {'title': f'Shared outcome {index}', 'status': 'in_progress'} for index in range(count)]})
    keys = progress.read_for_coordinator(scope)['taskKeys']
    r.args['board_task_keys'] = keys
    return r, progress, keys, _delegate(r, 'shared-evidence')


def test_shared_assignment_evidence_is_per_read_and_rechecks_its_generation(evidence, monkeypatch):
    from lib.conversations import coordinator_progress_evidence as module
    r, progress, keys, assignment = _shared_assignment(evidence)
    original = module._assignment_phase
    calls = []

    def counted(service, row):
        calls.append(row['id'])
        return original(service, row)

    monkeypatch.setattr(module, '_assignment_phase', counted)
    state = progress.read(principal=r.c.principal)
    items = [item for item in state['progressEvidence'] if item['taskKey'] in keys]
    assert len(items) == len(keys)
    assert all(item['assignmentId'] == assignment['id'] and item['phase'] == 'active' for item in items)
    assert all(item['lastEvidenceAt'] == 1_700_000_000_000 for item in items)
    assert calls == [assignment['id'], assignment['id']]  # initial phase and final phase recheck
    r.attempts[assignment['execution']['attemptId']]['status'] = 'completed'
    calls.clear()
    again = progress.read(principal=r.c.principal)
    assert all(item['phase'] == 'awaiting_review' for item in again['progressEvidence'])
    assert calls == [assignment['id'], assignment['id']]

    calls.clear()
    def revoke_before_final_phase(service, row):
        calls.append(row['id'])
        if len(calls) == 2:
            r.c.repo.revoke(assignment['id'], expected_revision=assignment['grant']['revision'])
        return original(service, row)
    monkeypatch.setattr(module, '_assignment_phase', revoke_before_final_phase)
    raced = progress.read(principal=r.c.principal)
    assert len(calls) == 2
    assert all(item['phase'] == 'unknown' and 'lastEvidenceAt' not in item
               and 'conversationId' not in item for item in raced['progressEvidence'])


def test_shared_evidence_failure_is_not_reused_for_other_tasks(evidence, monkeypatch):
    from lib.conversations import coordinator_progress_evidence as module
    from lib.storage.errors import StorageError
    r, progress, _, assignment = _shared_assignment(evidence)
    original = module._assignment_phase
    calls = []
    def temporarily_unavailable(service, row):
        calls.append(row['id'])
        if len(calls) == 1:
            def fail(*args, **kwargs):
                raise StorageError('database_unavailable', 'synthetic receipt failure')
            with monkeypatch.context() as scoped:
                scoped.setattr(service, '_view', fail)
                return original(service, row)
        return original(service, row)
    monkeypatch.setattr(module, '_assignment_phase', temporarily_unavailable)
    state = progress.read(principal=r.c.principal)
    assert [row['phase'] for row in state['progressEvidence']] == ['unknown', 'active', 'active']
    assert calls == [assignment['id']] * 3  # failure, retry, final receipt recheck


@pytest.mark.parametrize('changed', ['head', 'binding'])
def test_board_or_binding_change_during_progress_hydration_discards_all_receipts(evidence, monkeypatch, changed):
    from lib.conversations import coordinator_progress_evidence
    r, progress, keys, assignment = _shared_assignment(evidence)
    original = coordinator_progress_evidence.read_progress_evidence
    def racing(*args, **kwargs):
        rows = original(*args, **kwargs)
        if changed == 'head':
            progress.publish({'owner': 7, 'projectPath': '/project', 'coordinatorId': 'coordinator',
                              'bindingRevision': 1},
                             {'changes': [{'title': 'Shared outcome 0', 'progress': 'Changed'}]})
        else:
            r.c.binding.value['revision'] = 2
        return rows
    monkeypatch.setattr(coordinator_progress_evidence, 'read_progress_evidence', racing)
    state = progress.read(principal=r.c.principal)
    assert state['workEvidence'] == unknown_evidence()
    assert 'progressEvidence' not in state and 'idleTaskKeys' not in state


def test_board_http_respects_owner_tenant_and_chat_scope(flask_app, evidence, monkeypatch):
    from dataclasses import replace
    from tests.conftest import _SyncClient
    from lib.conversations import coordinator_progress
    from routes.api_v1 import project_brain
    r, progress, scope, keys = evidence
    bind(r)
    row = _delegate(r, 'http-tenant-fence')
    progress.dispatch = lambda _: {**row, 'execution': {**row['execution'], 'status': 'running'}}
    progress.publish(scope, {'changes': [{'title': 'First outcome',
        'blocker': {'kind': 'active_dispatch', 'assignmentId': row['id']}}]})
    actual = coordinator_progress.CoordinatorTaskProgress
    monkeypatch.setattr(coordinator_progress, 'CoordinatorTaskProgress',
        lambda owner, project, **kw: actual(owner, project, **kw) if kw else
        progress if owner == 7 else actual(owner, project, client=r.c.repo.client, bindings=r.c.binding))
    identity = {'principal': r.c.principal, 'owner': 7}
    monkeypatch.setattr(project_brain, '_owner', lambda: identity['owner'])
    monkeypatch.setattr(project_brain, 'request_principal', lambda: identity['principal'])
    http = _SyncClient(flask_app.test_client())

    def read():
        response = http.get('/api/v4/project/coordination/progress', query_string={'path': '/project'})
        assert response.status_code == 200
        return response.get_json()

    state = read()
    own = next(item for item in state['progressEvidence'] if item['taskKey'] == keys[0])
    assert own['phase'] == 'active' and own['conversationId'] == row['request']['recipientId']
    identity['principal'] = replace(r.c.principal, tenant_id='other')
    state = read()
    foreign = next(item for item in state['progressEvidence'] if item['taskKey'] == keys[0])
    assert foreign['phase'] == 'unknown' and 'conversationId' not in foreign and 'lastEvidenceAt' not in foreign
    identity['principal'] = replace(r.c.principal, scopes=frozenset({'conversations'}))
    assert next(item for item in read()['progressEvidence'] if item['taskKey'] == keys[0])['phase'] == 'unknown'
    identity['owner'] = 8
    identity['principal'] = replace(r.c.principal, owner_user_id=8)
    assert read()['board'] is None


@pytest.mark.parametrize('stored,principal,allowed', [
    (None, None, True), ('tenant-a', 'tenant-a', True),
    ('tenant-a', None, False), ('tenant-a', 'tenant-b', False), (None, 'tenant-a', False),
])
def test_assignment_evidence_requires_same_tenant_including_personal_scope(stored, principal, allowed, semantic_authority):
    from types import SimpleNamespace
    from lib.conversations.coordinator_progress_evidence import _linked_row
    row = {'request': {'projectPath': '/synthetic', 'coordinatorId': 'synthetic-lead'},
           'grant': {'owner': 7, 'tenant': stored, 'bindingRevision': 3}}
    repository = SimpleNamespace(read_point=lambda _: row)
    scope = {'coordinatorId': 'synthetic-lead', 'bindingRevision': 3}
    assert (_linked_row(repository, 7, '/synthetic', scope, 'synthetic-assignment', principal) is not None) is allowed


@pytest.mark.parametrize('next_status,phase', [('completed', 'awaiting_review'), ('cancelled', 'ended')])
def test_shared_evidence_rechecks_execution_transition_then_reads_new_state(evidence, monkeypatch, next_status, phase):
    from lib.conversations import coordinator_progress_evidence
    r, progress, _, assignment = _shared_assignment(evidence)
    original = coordinator_progress_evidence._last_evidence
    switched = False
    def switch_after_read(repository, row):
        nonlocal switched
        value = original(repository, row)
        if not switched:
            switched = True
            r.attempts[assignment['execution']['attemptId']]['status'] = next_status
        return value
    monkeypatch.setattr(coordinator_progress_evidence, '_last_evidence', switch_after_read)
    raced = progress.read(principal=r.c.principal)
    assert all(row['phase'] == 'unknown' and 'lastEvidenceAt' not in row
               for row in raced['progressEvidence'])
    later = progress.read(principal=r.c.principal)
    assert all(row['phase'] == phase for row in later['progressEvidence'])
    r.attempts[assignment['execution']['attemptId']]['status'] = 'running'
    assert all(row['phase'] == 'active' for row in progress.read(principal=r.c.principal)['progressEvidence'])


def test_missing_tenant_is_not_an_implicit_personal_grant(semantic_authority):
    from types import SimpleNamespace
    from lib.conversations.coordinator_progress_evidence import _linked_row
    row = {'request': {'projectPath': '/synthetic', 'coordinatorId': 'synthetic-lead'},
           'grant': {'owner': 7, 'bindingRevision': 3}}
    repository = SimpleNamespace(read_point=lambda _: row)
    assert _linked_row(repository, 7, '/synthetic',
                       {'coordinatorId': 'synthetic-lead', 'bindingRevision': 3}, 'missing-tenant', None) is None


def test_blocked_board_read_does_not_block_another_read_or_return_stale_evidence(evidence, monkeypatch):
    """A suspended synthetic storage exchange is isolated; a concurrent head write wins."""
    from concurrent.futures import ThreadPoolExecutor
    from threading import Event, get_ident
    r, progress, scope, keys = evidence
    bind(r)
    _delegate(r, 'held-read')
    client = r.c.repo.client()
    original = client.query
    entered, release = Event(), Event()
    blocked_thread = []

    def held(operation, payload, **kwargs):
        if blocked_thread and get_ident() == blocked_thread[0] and operation == 'project.dispatch.get':
            entered.set()
            assert release.wait(30), 'synthetic exchange was not released'
        return original(operation, payload, **kwargs)

    def read_suspended():
        blocked_thread.append(get_ident())
        return progress.read(principal=r.c.principal)

    monkeypatch.setattr(client, 'query', held)
    with ThreadPoolExecutor(max_workers=1) as executor:
        pending = executor.submit(read_suspended)
        try:
            assert entered.wait(30), 'synthetic storage exchange was not reached'
            assert not pending.done()
            current = progress.read(principal=r.c.principal)
            assert current['workEvidence']['rows'][0]['phase'] == 'active'
            progress.publish(scope, {'changes': [{'title': 'First outcome', 'progress': 'Newer synthetic evidence'}]})
        finally:
            release.set()
        old = pending.result(timeout=30)
    assert old['workEvidence'] == unknown_evidence()
    assert 'progressEvidence' not in old and 'idleTaskKeys' not in old
    assert progress.read(principal=r.c.principal)['board']['tasks'][0]['progress'] == 'Newer synthetic evidence'


def test_assignment_cannot_be_resolved_through_another_project_or_owner(evidence):
    from lib.conversations.coordinator_progress_evidence import _linked_row
    r, _, scope, _ = evidence
    bind(r)
    assignment = _delegate(r, 'other-project-fence')
    original = r.c.repo
    other_project = ProjectDispatchRepository(7, '/other-synthetic-project', client=original.client,
        conversations=original.conversations, binding_repository=r.c.binding)
    other_owner = ProjectDispatchRepository(8, '/project', client=original.client,
        conversations=original.conversations, binding_repository=r.c.binding)
    assert _linked_row(original, 7, '/project', scope, assignment['id'], r.c.principal.tenant_id) is not None
    assert _linked_row(other_project, 7, '/other-synthetic-project', scope,
                       assignment['id'], r.c.principal.tenant_id) is None
    assert _linked_row(other_owner, 8, '/project', scope,
                       assignment['id'], r.c.principal.tenant_id) is None
