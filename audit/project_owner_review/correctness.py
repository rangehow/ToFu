#!/usr/bin/env python3
"""Independent synthetic correctness audit for the scoped progress-evidence dedup.

This file is an audit artifact, never a product test. It selects ordinary
synthetic repository specs in an exact Git archive, then appends one independent
falsification probe for a race that the checked-in suite does not exercise:
a reused shared assignment is rechecked only by row/phase/time equality, while
the actual storage authority can hide a changed document version behind an
ABA-neutral row or behind a failed witness read.

Run from the audit worktree with the project venv:

    .venv/bin/python audit/project_owner_review/correctness.py \
        --candidate /tmp/tofu-1000-tmp/96637f2c6e22/progress-audit.BNIdOFSF/eba \
        --base /tmp/tofu-1000-tmp/96637f2c6e22/progress-audit.BNIdOFSF/base \
        --route-only

The eba, final2 and final3 product files are byte-identical for the two
progress owners; the archived blob digests below are the binding check.

The exact archived source blob digests are checked before pytest can import
anything. A temporary HOME/TMPDIR isolates SQLite and logs; synthetic principals
and fixtures only. No browser, network, production endpoint, real database,
credential, conversation, log or private session is read.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

EBA_PIN = 'eba4273478c886f5335fa5314aecb10c790f6357'
CANDIDATE_PIN = '28460f3e402ca5b8937a2c33bcaadac70f5a68fc'
BASE_PIN = 'b60c9dbdebfa7ad174dd14752caec10a8103411d'
EXPECTED = {
    'base': {
        'lib/conversations/coordinator_progress.py':
            '592f4cb8e7b8388550969e7eca92f5d54a0adf5f',
        'lib/conversations/coordinator_progress_evidence.py':
            'fa65952bb727bd89d510a353005d5e5358207cef',
    },
    'candidate': {
        'lib/conversations/coordinator_progress.py':
            '871ef1fe50752f6e8f8ba41f53fde562c7763083',
        'lib/conversations/coordinator_progress_evidence.py':
            '6f3281aa44fec2304b110cc0ab93ca94350ebeeb',
    },
}

PROBE = r'''
"""Independent synthetic probes appended outside the archive, never product tests."""
from copy import deepcopy
import pytest
from tests.storage.test_coordinator_segmented_allowance import (  # noqa: F401
    segmented_runtime, runtime, base_runtime, context)

pytest_plugins = ('tests.support.semantic_authorities',)
import os

_DEFAULT_REPRODUCER = pytest.mark.skipif(
    not os.environ.get('TOFU_AUDIT_REPRODUCERS'),
    reason='isolated reproducer: set TOFU_AUDIT_REPRODUCERS=1 to run')



@pytest.fixture
def audit_runtime(segmented_runtime, monkeypatch):
    """A fixture owned by this audit, independent of the author's board fixture.

    The pre-change fixture publishes a pending task without a typed blocker,
    which current board validation refuses; this fixture starts a valid board.
    """
    from lib.conversations.coordinator_progress import CoordinatorTaskProgress
    from lib.project_dispatch.repository import ProjectDispatchRepository
    from lib.project_dispatch.service import ProjectDispatchService
    r = segmented_runtime
    progress = CoordinatorTaskProgress(7, '/project', client=r.c.repo.client,
        bindings=r.c.binding, notify=lambda: None, arm=lambda: None)
    scope = {'owner': 7, 'projectPath': '/project', 'coordinatorId': 'coordinator',
             'bindingRevision': 1}
    progress.publish(scope, {'summary': 'Audit board', 'tasks': [
        {'title': 'Audit first outcome', 'status': 'in_progress'},
        {'title': 'Audit second outcome', 'status': 'in_progress'}]})
    keys = progress.read_for_coordinator(scope)['taskKeys']
    monkeypatch.setattr('lib.project_dispatch.repository.ProjectDispatchRepository',
        lambda owner, project, **kwargs: ProjectDispatchRepository(
            owner, project, conversations=r.c.conversations, **kwargs) if kwargs else r.c.repo)
    monkeypatch.setattr('lib.project_dispatch.service.ProjectDispatchService', ProjectDispatchService)
    monkeypatch.setattr('lib.turn_lifecycle.get_attempt', r.c.repo.attempt_get)
    monkeypatch.setattr(type(r.c.repo), 'get_workspace', lambda *args, **kwargs: None)
    return r, progress, scope, keys


def _shared(audit_runtime, count=2):
    from tests.storage.test_coordinator_board_work_evidence import _delegate
    from tests.project_mod.test_coordinator_request_budget import bind
    r, progress, scope, _ = audit_runtime
    bind(r)
    progress.publish(scope, {'summary': 'Synthetic shared', 'tasks': [
        {'title': f'Audit outcome {i}', 'status': 'in_progress'} for i in range(count)]})
    keys = progress.read_for_coordinator(scope)['taskKeys']
    r.args['board_task_keys'] = keys
    return r, progress, keys, _delegate(r, 'audit-shared')


@_DEFAULT_REPRODUCER
def test_audit_reproducer_equal_rows_hide_a_document_version_change(audit_runtime, monkeypatch):
    """A stored assignment was replaced by equal bytes between reuse reads.

    The checked-in contract says the outer read fences the current board record
    version and calls stable assignment IDs optimistic read fences, not atomic
    guarantees. This synthetic probe proves the cache's final witness does not
    include the storage document version; it cannot by itself prove a real
    writer produced this history, so the report labels that live reachability
    unverified.
    """
    r, progress, keys, assignment = _shared(audit_runtime)
    repository_class = type(r.c.repo)
    original = repository_class.read_point
    versions = iter([3, 4])
    seen = []

    def changed(repository, identity, *args, **kwargs):
        row = original(repository, identity, *args, **kwargs)
        seen.append((next(versions, 4), deepcopy(row)))
        return row

    monkeypatch.setattr(repository_class, 'read_point', changed)
    state = progress.read(principal=r.c.principal)
    shared = [row for row in state['progressEvidence']
              if row['taskKey'] in keys and row.get('assignmentId') == assignment['id']]
    assert len(seen) == 2 == len(shared)
    assert seen[0][0] != seen[1][0] and seen[0][1] == seen[1][1]
    assert all(row['phase'] == 'active' and 'conversationId' in row for row in shared)


@_DEFAULT_REPRODUCER
def test_audit_reproducer_revocation_between_work_and_progress_is_stale(audit_runtime, monkeypatch):
    """Expected contract: one route response's evidence sets do not straddle a revocation.

    read_evidence returns first; read_progress_evidence then sees the revoked
    row and reports ended while the earlier workEvidence still reports active.
    The outer head/binding fence is unchanged by revocation. This isolated
    reproducer records the inconsistency; it is skipped by default so the audit
    suite never asserts the stale response as intended behavior.
    """
    from lib.conversations import coordinator_progress_evidence as module
    r, progress, keys, assignment = _shared(audit_runtime)
    original = module.read_progress_evidence

    def revoke_then_read(*args, **kwargs):
        row = r.c.repo.read(assignment['id'])
        r.c.repo.revoke(assignment['id'], row['grant']['revision'])
        return original(*args, **kwargs)

    monkeypatch.setattr(module, 'read_progress_evidence', revoke_then_read)
    state = progress.read(principal=r.c.principal)
    work = next(row for row in state['workEvidence']['rows']
                if row['assignmentId'] == assignment['id'])
    progress_rows = [row for row in state['progressEvidence']
                     if row.get('assignmentId') == assignment['id']]
    assert work['phase'] != 'active', json.dumps(state['workEvidence'], sort_keys=True)
    assert progress_rows and all(row['phase'] == 'ended' for row in progress_rows)


@_DEFAULT_REPRODUCER
def test_audit_bound_execution_with_missing_receipts_claims_grant_time(audit_runtime):
    """A bound execution whose Turn and Attempt are gone reports grant time.

    _last_evidence falls back to grant.createdAt for any row without stamps,
    even when request.execution names a bound Turn/Attempt. That is the
    pre-existing behavior; this synthetic probe records it so the report can
    distinguish it from the dedup change and cannot claim a new red test.
    """
    r, progress, keys, assignment = _shared(audit_runtime)
    assert assignment['execution']
    r.turns.pop(assignment['execution']['turnId'], None)
    r.attempts.pop(assignment['execution']['attemptId'], None)
    state = progress.read(principal=r.c.principal)
    shared = [row for row in state['progressEvidence']
              if row['taskKey'] in keys and row.get('assignmentId') == assignment['id']]
    assert shared and all('lastEvidenceAt' in row for row in shared)
    assert all(row['lastEvidenceAt'] == int(assignment['grant']['createdAt'] * 1000)
               for row in shared)


# ─── Independent route/auth/SQL/repository probes ─────────────────────
# Capture the real classes before the archive's fixture replaces the module
# factories with synthetic ports.
from lib.conversations.coordinator_progress import CoordinatorTaskProgress as _ActualProgress
from lib.conversations.project_coordination import ProjectCoordinationRepository as _ActualCoordinationRepository
from lib.conversations.repository import ConversationRepository as _ActualConversationRepository
from lib.project_dispatch.repository import ProjectDispatchRepository as _ActualDispatchRepository

from copy import deepcopy
import json
from types import SimpleNamespace
import time
import uuid

pytestmark = [
    pytest.mark.api,
    pytest.mark.parametrize('semantic_authority', ['sqlite'], indirect=True),
]

_OWNER = 7
_TENANT = 'tenant-a'
_FOREIGN_TENANT = 'tenant-other'
_PROJECT = '/project'
_COORDINATOR = 'coordinator'


def _create_key(owner, tenant, scopes, name):
    from lib.api_keys import create_key
    _row, token = create_key(
        name=f'audit-{name}', scopes=list(scopes), owner_user_id=owner,
        tenant_id=tenant)
    return token


def _seed_actual_binding(factory):
    from lib.conversations.project_coordination import NAMESPACE
    _path, key = _ActualCoordinationRepository(_OWNER, client=factory)._identity(_PROJECT)
    factory(write=True).command('record.put', {
        'namespace': NAMESPACE,
        'key': key,
        'value': {'user_id': _OWNER, 'projectPath': _PROJECT,
                  'conversationId': _COORDINATOR},
        'expected_version': 0,
    }, 'audit-binding:' + uuid.uuid4().hex)


def _bump_actual_binding(factory):
    from lib.conversations.project_coordination import NAMESPACE
    _path, key = _ActualCoordinationRepository(_OWNER, client=factory)._identity(_PROJECT)
    current = factory().query('record.get', {'namespace': NAMESPACE, 'key': key})
    assert current is not None
    factory(write=True).command('record.put', {
        'namespace': NAMESPACE,
        'key': key,
        'value': deepcopy(current['value']),
        'expected_version': current['version'],
    }, 'audit-binding-bump:' + uuid.uuid4().hex)


def _route_client():
    from quart import Quart
    from routes.api_v1 import project_brain
    from routes.api_v1.auth import attach_rate_headers, auth_before_request
    from tests.conftest import _SyncClient

    app = Quart('progress-audit', static_folder=None)
    app.config['TESTING'] = True
    app.before_request(auth_before_request)
    app.after_request(attach_rate_headers)
    app.register_blueprint(project_brain.api_v1_project_brain_bp)
    return _SyncClient(app.test_client())


@pytest.fixture
def route_env(segmented_runtime, monkeypatch):
    from lib.storage import service as storage_service

    r = segmented_runtime
    factory = r.c.repo.client
    monkeypatch.setattr(storage_service, '_runtime',
                        SimpleNamespace(client=lambda **kwargs: factory(**kwargs)))

    for conversation_id in (_COORDINATOR, 'recipient'):
        try:
            factory(write=True).command('conversation.create', {
                'conv_id': conversation_id, 'user_id': _OWNER,
                'title': 'Synthetic ' + conversation_id,
                'created_at': int(time.time() * 1000),
                'updated_at': int(time.time() * 1000),
                'settings': {'projectPath': _PROJECT},
            }, 'audit-conversation-' + conversation_id)
        except Exception as exc:
            if 'conflict' not in str(exc).lower():
                raise
    _seed_actual_binding(factory)
    # Worker births create conversations through the process runtime; the
    # admitted repository must read those same conversations, not the older
    # in-memory fixture rows.  The binding port stays the synthetic fixture.
    r.c.repo.conversations = _ActualConversationRepository(factory)

    bindings = _ActualCoordinationRepository(_OWNER, client=factory)
    progress = _ActualProgress(
        _OWNER, _PROJECT, client=factory, bindings=bindings,
        notify=lambda: None, arm=lambda: None)
    scope = progress._scope()[0]
    assert scope is not None

    r.c.binding.value.update(projectPath=_PROJECT, conversationId=_COORDINATOR,
                             availability='available', revision=1)

    owner_token = _create_key(_OWNER, _TENANT, ('conversations', 'chat'), 'owner-a')
    foreign_token = _create_key(_OWNER, _FOREIGN_TENANT, ('conversations', 'chat'), 'owner-other-tenant')
    read_only_token = _create_key(_OWNER, _TENANT, ('conversations',), 'owner-no-chat')
    other_owner_token = _create_key(_OWNER + 1, _TENANT, ('conversations', 'chat'), 'other-owner')

    return SimpleNamespace(
        r=r, factory=factory, progress=progress, scope=scope,
        http=_route_client(), owner_token=owner_token, foreign_token=foreign_token,
        read_only_token=read_only_token, other_owner_token=other_owner_token,
    )


def _seed_board(env, titles, *, blocked=False):
    from tests.project_mod.test_coordinator_request_budget import bind
    bind(env.r)
    env.progress.publish(env.scope, {
        'summary': 'Synthetic audit board',
        'tasks': [{'title': title, 'status': 'in_progress'} for title in titles],
    })
    published = env.progress.publish(env.scope, {
        'summary': 'Synthetic audit board',
        'tasks': [{'title': title, 'status': 'in_progress'} for title in titles],
    })
    keys = published['taskKeys']
    assert len(keys) == len(titles)
    env.r.args['board_task_keys'] = keys
    env.r.args['idempotency_key'] = 'audit-delegate:' + uuid.uuid4().hex
    outcome = env.r.call('delegate_project_work', **env.r.args)
    assert outcome.get('dispatch') == 'accepted', outcome
    assignment = env.r.c.repo.read(outcome['assignment_id'])
    env.assignment = assignment
    env.keys = keys
    execution = assignment['execution']
    attempt = env.r.attempts[execution['attemptId']]
    turn = env.r.turns[execution['turnId']]
    attempt.setdefault('createdAt', 1_234_567)
    turn.setdefault('createdAt', 1_234_568)
    if blocked:
        env.progress.publish(env.scope, {
            'summary': 'Synthetic audit board',
            'tasks': [{'title': title, 'status': 'in_progress',
                       'blocker': {'kind': 'active_dispatch',
                                   'assignmentId': assignment['id']}}
                      for title in titles],
        })
    return assignment, keys


def _state(env, token):
    response = env.http.get(
        '/api/v1/project/coordination/progress',
        query_string={'path': _PROJECT},
        headers={'Authorization': f'Bearer {token}'})
    assert response.status_code == 200, response.data
    body = response.get_json()
    assert isinstance(body, dict), body
    return body


def _progress_row(state, key):
    return next(row for row in state['progressEvidence'] if row['taskKey'] == key)


def test_foreign_tenant_cannot_hydrate_linked_worker_evidence(route_env):
    env = route_env
    assignment, keys = _seed_board(env, ['Tenant fence'], blocked=True)
    own = _state(env, env.owner_token)
    own_row = _progress_row(own, keys[0])
    assert own_row['assignmentId'] == assignment['id']
    assert own_row['phase'] == 'active'
    assert own_row['conversationId'] == assignment['request']['recipientId']
    assert own['workEvidence']['rows'][0]['phase'] == 'active'

    foreign = _state(env, env.foreign_token)
    row = _progress_row(foreign, keys[0])
    assert row['assignmentId'] == assignment['id']
    assert row['phase'] == 'unknown'
    assert 'conversationId' not in row and 'lastEvidenceAt' not in row
    assert foreign['workEvidence'] == {
        'scope': 'latest_request', 'coverage': 'unknown',
        'requestId': None, 'sourceTurnId': None, 'rows': []}


def test_missing_chat_scope_keeps_board_links_but_hydrates_no_worker(route_env):
    env = route_env
    assignment, keys = _seed_board(env, ['Scope fence'], blocked=True)
    state = _state(env, env.read_only_token)
    row = _progress_row(state, keys[0])
    assert row['assignmentId'] == assignment['id']
    assert row['phase'] == 'unknown'
    assert 'conversationId' not in row and 'lastEvidenceAt' not in row
    assert state['workEvidence']['rows'] == []


def test_other_owner_does_not_read_this_projects_board(route_env):
    env = route_env
    _seed_board(env, ['Owner fence'], blocked=True)
    state = _state(env, env.other_owner_token)
    assert state['board'] is None
    assert 'progressEvidence' not in state
    assert state['workEvidence']['rows'] == []


def test_binding_change_during_progress_hydration_discards_both_evidence_sets(route_env, monkeypatch):
    env = route_env
    _seed_board(env, ['Binding fence'], blocked=True)
    from lib.conversations import coordinator_progress_evidence
    original = coordinator_progress_evidence.read_progress_evidence

    def racing(*args, **kwargs):
        rows = original(*args, **kwargs)
        _bump_actual_binding(env.factory)
        return rows

    monkeypatch.setattr(coordinator_progress_evidence, 'read_progress_evidence', racing)
    state = _state(env, env.owner_token)
    assert state['workEvidence'] == {
        'scope': 'latest_request', 'coverage': 'unknown',
        'requestId': None, 'sourceTurnId': None, 'rows': []}
    assert 'progressEvidence' not in state


def test_shared_assignment_reads_once_per_request_and_refreshes_next_request(route_env, monkeypatch):
    env = route_env
    _seed_board(env, ['Shared one', 'Shared two', 'Shared three'], blocked=True)
    original = _ActualDispatchRepository.read_point
    calls = []

    def counted(repository, assignment_id):
        calls.append(assignment_id)
        return original(repository, assignment_id)

    monkeypatch.setattr(_ActualDispatchRepository, 'read_point', counted)
    state = _state(env, env.owner_token)
    assert all(row['phase'] == 'active' for row in state['progressEvidence'])
    assert len(calls) == 2, calls

    env.r.attempts[env.assignment['execution']['attemptId']]['status'] = 'completed'
    calls.clear()
    next_state = _state(env, env.owner_token)
    assert all(row['phase'] == 'awaiting_review' for row in next_state['progressEvidence'])
    assert len(calls) == 2, calls


def test_shared_assignment_final_fence_invalidates_a_changed_phase(route_env, monkeypatch):
    env = route_env
    _seed_board(env, ['Race one', 'Race two', 'Race three'], blocked=True)
    original = _ActualDispatchRepository.read_point
    calls = []

    def racing(repository, assignment_id):
        row = original(repository, assignment_id)
        calls.append(assignment_id)
        if len(calls) == 2:
            env.r.attempts[env.assignment['execution']['attemptId']]['status'] = 'completed'
        return row

    monkeypatch.setattr(_ActualDispatchRepository, 'read_point', racing)
    state = _state(env, env.owner_token)
    assert state['progressEvidence']
    assert all(row['phase'] == 'unknown' for row in state['progressEvidence'])
    assert all('conversationId' not in row and 'lastEvidenceAt' not in row
               for row in state['progressEvidence'])


def test_shared_assignment_read_failure_is_not_memoized(route_env, monkeypatch):
    env = route_env
    _seed_board(env, ['Retry one', 'Retry two', 'Retry three'], blocked=True)
    from lib.storage.errors import StorageError
    original = _ActualDispatchRepository.read_point
    calls = []

    def fail_once(repository, assignment_id):
        calls.append(assignment_id)
        if len(calls) == 1:
            raise StorageError('database_unavailable', 'synthetic point-read failure')
        return original(repository, assignment_id)

    monkeypatch.setattr(_ActualDispatchRepository, 'read_point', fail_once)
    state = _state(env, env.owner_token)
    assert [row['phase'] for row in state['progressEvidence']] == [
        'unknown', 'active', 'active']
    assert len(calls) == 3, calls


@pytest.mark.parametrize('attempt_status,expected', [
    ('completed', 'awaiting_review'), ('cancelled', 'ended')])
def test_terminal_attempt_state_is_projected(route_env, attempt_status, expected):
    env = route_env
    _seed_board(env, ['Terminal'], blocked=True)
    env.r.attempts[env.assignment['execution']['attemptId']]['status'] = attempt_status
    state = _state(env, env.owner_token)
    row = _progress_row(state, env.keys[0])
    assert row['phase'] == expected
    assert row['assignmentId'] == env.assignment['id']
    assert row['conversationId'] == env.assignment['request']['recipientId']


def test_missing_execution_receipt_is_unknown_not_running(route_env):
    env = route_env
    _seed_board(env, ['Missing receipt'], blocked=True)
    env.r.attempts.pop(env.assignment['execution']['attemptId'])
    state = _state(env, env.owner_token)
    row = _progress_row(state, env.keys[0])
    assert row['phase'] == 'unknown'
    assert row['assignmentId'] == env.assignment['id']


_ROUTE_REPRODUCER = pytest.mark.skipif(
    not os.environ.get('TOFU_AUDIT_REPRODUCERS'),
    reason='isolated reproducer: set TOFU_AUDIT_REPRODUCERS=1 to run')


@_ROUTE_REPRODUCER
def test_reproducer_post_work_evidence_revocation_is_not_rechecked(route_env, monkeypatch):
    env = route_env
    _seed_board(env, ['Revocation gap'], blocked=True)
    from lib.conversations import coordinator_progress_evidence
    original = coordinator_progress_evidence.read_progress_evidence

    def revoke_between(*args, **kwargs):
        current = env.r.c.repo.read(env.assignment['id'])
        env.r.c.repo.revoke(env.assignment['id'],
                            expected_revision=current['grant']['revision'])
        return original(*args, **kwargs)

    monkeypatch.setattr(coordinator_progress_evidence, 'read_progress_evidence', revoke_between)
    state = _state(env, env.owner_token)
    active = [row for row in state['workEvidence']['rows'] if row['phase'] == 'active']
    assert not active, json.dumps(state['workEvidence'], sort_keys=True)
    assert all(row['phase'] == 'ended' for row in state['progressEvidence'])


def test_shared_assignment_final_read_failure_keeps_unknown_rows(route_env, monkeypatch):
    env = route_env
    _seed_board(env, ['Fence read one', 'Fence read two'], blocked=True)
    from lib.storage.errors import StorageError
    original = _ActualDispatchRepository.read_point
    calls = []

    def fail_fence(repository, assignment_id):
        calls.append(assignment_id)
        if len(calls) == 2:
            raise StorageError('database_unavailable', 'synthetic final fence failure')
        return original(repository, assignment_id)

    monkeypatch.setattr(_ActualDispatchRepository, 'read_point', fail_fence)
    state = _state(env, env.owner_token)
    assert 'progressEvidence' in state, json.dumps(state, sort_keys=True)
    assert len(state['progressEvidence']) == 2, state.get('progressEvidence')
    assert all(row['phase'] == 'unknown' and 'conversationId' not in row
               for row in state['progressEvidence'])


@_ROUTE_REPRODUCER
def test_reproducer_transient_attempt_reads_do_not_publish_grant_time(route_env, monkeypatch):
    env = route_env
    _seed_board(env, ['Time one', 'Time two', 'Time three'], blocked=True)
    from lib.storage.errors import StorageError
    original = _ActualDispatchRepository.get_attempt
    calls = []

    def transient(repository, attempt_id):
        calls.append(attempt_id)
        if len(calls) <= 2:
            raise StorageError('database_unavailable', 'synthetic Attempt read failure')
        return original(repository, attempt_id)

    monkeypatch.setattr(_ActualDispatchRepository, 'get_attempt', transient)
    state = _state(env, env.owner_token)
    attempt = env.r.attempts[env.assignment['execution']['attemptId']]
    expected = max(int(attempt[field]) for field in ('createdAt', 'startedAt', 'settledAt')
                   if type(attempt.get(field)) is int and attempt[field] > 0)
    turn = env.r.turns.get(attempt.get('turnId')) or {}
    for field in ('createdAt', 'updatedAt'):
        if type(turn.get(field)) is int and turn[field] > 0:
            expected = max(expected, turn[field])
    grant_time = int(env.assignment['grant']['createdAt'] * 1000)
    assert expected != grant_time
    observed = [row.get('lastEvidenceAt') for row in state['progressEvidence']]
    assert observed == [expected] * len(env.keys), json.dumps(
        {'observed': observed, 'expected': expected, 'grant_ms': grant_time,
         'calls': len(calls)}, sort_keys=True)
'''


def die(message: str) -> 'NoReturn':
    raise SystemExit(message)


def blob_digest(path: Path) -> str:
    data = path.read_bytes()
    return hashlib.sha1(b'blob %d\0' % len(data) + data).hexdigest()


def verify_tree(label: str, root: Path) -> None:
    for relative, expected in EXPECTED[label].items():
        path = root / relative
        if not path.is_file():
            die(f'{label}: missing {path}')
        actual = blob_digest(path)
        if actual != expected:
            die(f'{label}: {relative} blob {actual} != {expected}')


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--candidate', type=Path, required=True)
    parser.add_argument('--base', type=Path, required=True)
    parser.add_argument('--baseline-run', action='store_true',
                        help='run only the common evidence spec and probe on the base tree')
    parser.add_argument('--route-only', action='store_true',
                        help='run only the independent probe, not checked-in named tests')
    parser.add_argument('--keep-probe', action='store_true')
    args = parser.parse_args()
    candidate = args.candidate.resolve()
    base = args.base.resolve()
    if args.baseline_run:
        verify_tree('base', candidate)
        selected = [] if args.route_only else [
            'tests/project_mod/test_coordinator_progress_evidence.py']
        pin = BASE_PIN
    else:
        verify_tree('candidate', candidate)
        pin = EBA_PIN if candidate.name == 'eba' else CANDIDATE_PIN
        selected = [] if args.route_only else [
        'tests/storage/test_coordinator_board_work_evidence.py::'
        'test_evidence_preserves_dispatch_access',
        'tests/storage/test_coordinator_board_work_evidence.py::'
        'test_shared_assignment_evidence_is_per_read_and_rechecks_its_generation',
        'tests/storage/test_coordinator_board_work_evidence.py::'
        'test_shared_evidence_failure_is_not_reused_for_other_tasks',
        'tests/storage/test_coordinator_board_work_evidence.py::'
        'test_board_http_respects_owner_tenant_and_chat_scope',
        'tests/storage/test_coordinator_board_work_evidence.py::'
        'test_assignment_evidence_requires_same_tenant_including_personal_scope',
        'tests/storage/test_coordinator_board_work_evidence.py::'
        'test_missing_tenant_is_not_an_implicit_personal_grant',
        'tests/storage/test_coordinator_board_work_evidence.py::'
        'test_board_or_binding_change_during_progress_hydration_discards_all_receipts',
        'tests/storage/test_coordinator_board_work_evidence.py::'
        'test_linked_progress_evidence_never_hydrates_a_foreign_tenant',
        'tests/storage/test_coordinator_board_work_evidence.py::'
        'test_shared_evidence_rechecks_execution_transition_then_reads_new_state',
            'tests/project_mod/test_coordinator_progress_evidence.py',
        ]
    probe_path = candidate / 'tests/storage/test_audit_progress_document_version.py'
    probe_path.write_text(PROBE, encoding='utf-8')
    command = [
        sys.executable, '-m', 'pytest', '-q', '-p', 'no:cacheprovider',
        '--rootdir', str(candidate), '-c', str(candidate / 'pyproject.toml'),
        *selected, str(probe_path),
    ]
    environment = {
        'HOME': os.environ.get('HOME', ''),
        'PATH': os.environ.get('PATH', '/usr/bin:/bin'),
        'LANG': 'C.UTF-8',
        'PYTHONPATH': str(candidate),
        'PYTHONDONTWRITEBYTECODE': '1',
        'PYTHONHASHSEED': '0',
        'TMPDIR': os.environ.get('TMPDIR', '/tmp'),
        'TOFU_RUNTIME_REPLICA': 'off',
        'TOFU_CODEX_SHARED_LOGIN': '0',
        'TOFU_AUDIT_ARCHIVE_ROOT': str(candidate),
        'TOFU_AUDIT_REPRODUCERS': os.environ.get('TOFU_AUDIT_REPRODUCERS', ''),
    }
    with tempfile.TemporaryDirectory(prefix='progress-correctness-') as home:
        environment['HOME'] = home
        environment['TMPDIR'] = home
        (Path(home) / 'data').mkdir()
        try:
            result = subprocess.run(command, cwd=candidate, env=environment, text=True)
        finally:
            if not args.keep_probe:
                probe_path.unlink(missing_ok=True)
    print(json.dumps({'tested_tree': str(candidate), 'comparison_base': str(base),
                      'tested_pin': pin, 'exit': result.returncode}, sort_keys=True))
    return result.returncode


if __name__ == '__main__':
    raise SystemExit(main())
