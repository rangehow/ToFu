"""Restart recovery for independent review loops.

A review loop is durable in ``project.review_loop.v1`` and advances only when
its Coordinator polls it. These synthetic specifications cover the two restart
states the owner reported: the reviewer is still running, and the reviewer's
result is already stored but no poll has displayed it. They prove the loop is
re-listed from its own record (not a transcript handle) and that the assignment
view names the handle without starting, accepting or repeating any Worker.
"""
from copy import deepcopy

import pytest

from lib.conversations import coordinator_births, review_loops
from lib.conversations.coordinator_continuation import continuation_context
from lib.project_dispatch.repository import ProjectDispatchError
from tests.project_mod.test_coordinator_continuation import run, end, activate  # noqa: F401
from tests.project_mod.test_coordinator_continuation_context import wake_inputs, _settle_request_turn  # noqa: F401
from tests.project_mod.test_coordinator_workers import runtime, base_runtime, context  # noqa: F401
from tests.project_mod.test_coordinator_result_wake import board  # noqa: F401
from tests.project_mod.test_review_loops import Records, SCOPE

pytestmark = pytest.mark.unit

SCOPE = {**SCOPE, 'tenant_id': 'tenant-a'}


def _restart_task(r):
    """The same Coordinator task after a process restart: process-local births are gone."""
    task = dict(r.task)
    task.pop(coordinator_births.BIRTHS_KEY, None)
    return task


def _start_review(r, monkeypatch, key):
    monkeypatch.setattr(review_loops, '_client', Records())
    delegated = r.call('delegate_project_work', **{
        **r.args, 'idempotency_key': key,
        'review': {'reviewers': [{'role': 'correctness'}], 'subject': 'synthetic artifact'}})
    loop_id, author = delegated['review_loop_id'], delegated['assignment_id']
    end(r, r.c.repo.read(author))
    state = r.call('poll', ids=[loop_id])['review_loops'][0]
    reviewer = state['rounds'][0]['reviewers']['correctness']
    # Let the asynchronous reviewer birth materialize before simulating a restart.
    r.call('poll', ids=[reviewer], wait_s=0.2)
    assert r.c.repo.read(reviewer)['execution'] is not None
    return loop_id, author, reviewer


def _reviewer_turn(r, reviewer):
    execution = r.c.repo.read(reviewer)['execution']
    return execution['attemptId'], r.turns[execution['turnId']]


def test_assignment_view_exposes_the_loop_for_author_and_reviewer(wake_inputs, monkeypatch):
    r = wake_inputs
    loop_id, author, reviewer = _start_review(r, monkeypatch, 'expose-loop')
    author_view = r.call('get_project_assignment', assignment_id=author, view='full')
    reviewer_view = r.call('get_project_assignment', assignment_id=reviewer, view='full')
    assert author_view['request']['reviewLoopId'] == loop_id
    assert reviewer_view['request']['reviewLoopId'] == loop_id
    assert loop_id in reviewer_view['request']['brief']


def test_continuation_lists_the_loop_without_starting_a_reviewer(wake_inputs, monkeypatch):
    r = wake_inputs
    monkeypatch.setattr(review_loops, '_client', Records())
    delegated = r.call('delegate_project_work', **{
        **r.args, 'idempotency_key': 'continuation-loop',
        'review': {'reviewers': [{'role': 'correctness'}]}})
    loop_id, author = delegated['review_loop_id'], delegated['assignment_id']
    end(r, r.c.repo.read(author))
    _settle_request_turn(r)
    assert r.wake() == ['accepted']
    content = r.inputs['coordinator'][-1]
    assert 'Pending independent reviews' in content
    assert loop_id in content and author in content
    assert len(r.created) == 1  # Passive discovery starts no reviewer.


def test_restart_while_reviewer_runs_relists_the_loop_and_starts_no_duplicate(wake_inputs, monkeypatch):
    r = wake_inputs
    loop_id, _author, reviewer = _start_review(r, monkeypatch, 'restart-running')
    assert r.c.repo.read(reviewer)['execution'] is not None
    fresh = _restart_task(r)
    pending = review_loops.pending_for_scope(SCOPE, client=review_loops._client())
    assert [loop['loop_id'] for loop in pending] == [loop_id]
    assert pending[0]['status'] == 'reviewing'
    assert pending[0]['workers'] == [{'assignment_id': reviewer, 'role': 'correctness'}]
    created = len(r.created)
    snapshot = review_loops.wait(fresh, SCOPE, [loop_id], wait_s=0)
    view = snapshot['review_loops'][0]
    assert view['status'] == 'reviewing'
    assert view['pending'] == [reviewer]
    assert view['unavailable'] == []
    assert len(r.created) == created  # The durable reviewer is reused, never re-derived.


def test_restart_with_a_persisted_reviewer_result_lists_then_displays_the_verdict(wake_inputs, monkeypatch):
    r = wake_inputs
    loop_id, _author, reviewer = _start_review(r, monkeypatch, 'restart-result')
    attempt_id, turn = _reviewer_turn(r, reviewer)
    turn['projection']['content'] = 'The table matches its source.\nREVIEW_FACT: observed@1\nREVIEW_VERDICT: pass'
    r.attempts[attempt_id]['status'] = 'completed'
    r.attempts[attempt_id]['settledAt'] = int(r.c.now[0] * 1000)
    monkeypatch.setattr(review_loops._Ports, 'evidence_current', lambda self, view, bindings: True)

    pending = review_loops.pending_for_scope(SCOPE, client=review_loops._client())
    assert [loop['loop_id'] for loop in pending] == [loop_id]

    _settle_request_turn(r)
    assert r.wake() == ['accepted']
    content = r.inputs['coordinator'][-1]
    assert 'Pending independent reviews' in content
    assert loop_id in content and reviewer in content
    # The wake is the live Coordinator attempt that may now advance the loop.
    activate(r)
    fresh = _restart_task(r)
    snapshot = review_loops.wait(fresh, SCOPE, [loop_id], wait_s=0)
    view = snapshot['review_loops'][0]
    assert view['status'] == 'passed'
    assert view['rounds'][0]['verdicts'] == {'correctness': 'pass'}
    assert r.c.repo.read(reviewer)['review']['decision'] == 'accept'


def test_get_project_workers_and_zero_argument_poll_relist_after_restart(wake_inputs, monkeypatch):
    r = wake_inputs
    monkeypatch.setattr(review_loops, '_client', Records())
    delegated = r.call('delegate_project_work', **{
        **r.args, 'idempotency_key': 'list-after-restart',
        'review': {'reviewers': [{'role': 'correctness'}]}})
    loop_id, author = delegated['review_loop_id'], delegated['assignment_id']
    end(r, r.c.repo.read(author))
    r.task.pop(coordinator_births.BIRTHS_KEY, None)

    listing = r.call('get_project_workers', scope='project')
    loops = listing.get('review_loops') or []
    assert [loop['loop_id'] for loop in loops] == [loop_id]
    assert loops[0]['status'] == 'authoring'
    assert loops[0]['workers'] == [{'assignment_id': author, 'role': 'author'}]

    running = r.call('poll')
    assert [loop['loop_id'] for loop in running.get('review_loops') or []] == [loop_id]


def test_legacy_loop_without_an_assignment_link_is_listed_for_its_coordinator(monkeypatch):
    records = Records()
    loop = review_loops.create(SCOPE, loop_id='review-loop-' + 'a' * 24, author_assignment_id='legacy-author',
                               title='Legacy reviewed delegation', brief='Audit it',
                               review={'reviewers': [{'role': 'correctness'}]}, client=records)
    pending = review_loops.pending_for_scope(SCOPE, client=records)
    assert [item['loop_id'] for item in pending] == [loop['loopId']]
    assert pending[0]['status'] == 'authoring'
    assert pending[0]['workers'] == [{'assignment_id': 'legacy-author', 'role': 'author'}]
    assert review_loops.pending_for_scope({**SCOPE, 'conversation_id': 'other-lead'}, client=records) == []


def test_missing_reviewer_is_unproven_pending_not_a_failed_review(monkeypatch):
    records = Records()
    loop = review_loops.create(SCOPE, loop_id='review-loop-' + 'b' * 24, author_assignment_id='author',
                               title='Synthetic', brief='Audit it',
                               review={'reviewers': [{'role': 'correctness'}]}, client=records)
    stored, version = review_loops.read(SCOPE, loop['loopId'], client=records)
    stored['rounds'] = [{'round': 1,
                         'author': {'assignmentId': 'author', 'attemptId': 'author-attempt',
                                    'turnId': 'author-turn', 'resultRevision': 1, 'checkpointSha': None},
                         'reviewers': [{'label': 'correctness', 'assignmentId': 'missing-reviewer',
                                        'verdict': None}],
                         'findings': None, 'rework': None}]
    review_loops.save(SCOPE, stored, version, client=records)

    class MissingPorts:
        def view(self, identity, *, settlement_only=False):
            return {'assignmentId': identity, 'execution': None, 'review': None, 'missing': True}

        def evidence_current(self, view, bindings):
            return True

    snapshot = review_loops.wait({}, SCOPE, [loop['loopId']], wait_s=0, ports=MissingPorts(), client=records)
    view = snapshot['review_loops'][0]
    assert view['status'] == 'reviewing'
    assert view['pending'] == ['missing-reviewer']
    assert view['unavailable'] == ['missing-reviewer']
    assert view.get('outcome') is None


def test_ports_view_reports_absence_as_unproven_pending():
    port = review_loops._Ports.__new__(review_loops._Ports)
    port.task, port.scope = {}, SCOPE

    class Service:
        def view_for_coordinator(self, identity, **kwargs):
            raise ProjectDispatchError('assignment not found')

    port.service = Service()
    view = port.view('synthetic-missing', settlement_only=True)
    assert view['execution'] is None
    assert view['missing'] is True


def test_binding_and_tenant_mismatch_do_not_list_or_advance_the_loop():
    records = Records()
    loop = review_loops.create(SCOPE, loop_id='review-loop-' + 'c' * 24, author_assignment_id='author',
                               title='Synthetic', brief='Audit it',
                               review={'reviewers': [{'role': 'correctness'}]}, client=records)
    with pytest.raises(ValueError, match='another Coordinator binding'):
        review_loops.read({**SCOPE, 'binding_revision': 2}, loop['loopId'], client=records)
    with pytest.raises(PermissionError, match='another tenant'):
        review_loops.read({**SCOPE, 'tenant_id': 'tenant-b'}, loop['loopId'], client=records)
    assert review_loops.pending_for_scope({**SCOPE, 'tenant_id': 'tenant-b'}, client=records) == []


def test_poll_error_never_claims_no_effect_when_the_outcome_is_unknown():
    from lib.conversations.coordinator_tools import refusal_payload
    assert refusal_payload('poll', RuntimeError('synthetic lost acknowledgement'))['execution_started'] is None
