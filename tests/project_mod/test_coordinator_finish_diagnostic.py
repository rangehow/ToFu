"""Incomplete finish exposes observations, without execution or settlement."""
from copy import deepcopy
import json

import pytest

from tests.project_mod.test_coordinator_continuation import (
    run, runtime, base_runtime, context, ready, activate, delegate, end, report, controls,
)
from tests.project_mod.test_coordinator_worker_handoff import next_human_attempt
from lib.project_dispatch import continuation
__all__ = ['run']

pytestmark = pytest.mark.unit


@pytest.fixture(autouse=True)
def lane_hints(monkeypatch):
    monkeypatch.setattr(continuation, '_LANE_HOLDS', {})
    monkeypatch.setattr(continuation, '_LANE_OBSERVATIONS', {})


def queued_stage(r, monkeypatch, key='stage-b'):
    dispatch = r.service.dispatch_authorized
    monkeypatch.setattr(r.service, 'dispatch_authorized', lambda binding: {'dispatch': 'deferred'})
    result = r.call('delegate_project_work', **{**r.args, 'idempotency_key': key})
    monkeypatch.setattr(r.service, 'dispatch_authorized', dispatch)
    assert result['dispatch'] == 'deferred', result
    return r.c.repo.read(result['assignment_id'])


def diagnostic(result):
    assert result['execution_started'] is False
    assert 'Unfinished/unreviewed' in result['error']
    assert 'not permission' in result['error']
    tail = result['error'].split(' Registered work diagnostic: ')[1]
    shown, _ = json.JSONDecoder().raw_decode(tail)  # a row-order sentence may follow
    return shown


def failed_without_output(r, key='one'):
    """A Worker whose attempt failed before its Turn produced any answer text."""
    worker = delegate(r, key)
    end(r, worker, 'failed', delivered=False)
    r.turns[worker['execution']['turnId']]['projection'] = {}
    assert r.wake() == []  # A live original human task owns follow-through.
    r.attempts['coordinator-attempt']['status'] = 'completed'
    assert r.wake() == ['accepted']
    return worker


def rework(r, worker, note='Its result is superseded by the repair'):
    receipt = r.call('review_project_work', assignment_id=worker['id'], result_revision=1,
                     decision='rework', note=note)
    assert receipt['decision'] == 'rework', receipt
    return receipt


def repair(r, worker, key='repair'):
    """A new assignment linked to the reworked result by the structured ``reworkOf`` pin."""
    row = r.c.repo.read(worker['id'])
    result = r.call('delegate_project_work', **{
        **r.args, 'idempotency_key': key,
        'rework_of': {'assignmentId': worker['id'], 'grantRevision': row['grant']['revision'],
                      'resultRevision': 1}})
    assert result['dispatch'] == 'accepted', result
    return result['assignment_id']


def settle_request(r):
    """Wake the Coordinator once the Workers settled and activate its continuation."""
    assert r.wake() == []  # A live original human task owns follow-through.
    r.attempts['coordinator-attempt']['status'] = 'completed'
    assert r.wake() == ['accepted']
    activate(r)


def notice_turn(r):
    """A Turn with no request account of its own, like the live project-message wake.

    ``original_delegation`` then falls back to this Turn's own attempt, which no
    assignment can carry: exactly the state in which the finish used to report a
    missing delegated request after every assignment had been cancelled.
    """
    r.turns['notice-turn'] = {'conversationId': 'coordinator', 'turnId': 'notice-turn',
                              'actor': 'assistant', 'parentTurnId': 'human-turn',
                              'projectionRevision': 1, 'currentAttemptId': 'notice-attempt',
                              'createdAt': 1_001_500}
    r.attempts['notice-attempt'] = {'conversationId': 'coordinator', 'turnId': 'notice-turn',
                                    'attemptId': 'notice-attempt', 'taskId': 'notice-task',
                                    'status': 'running', 'createdAt': 1_001_500}
    r.task.update(id='notice-task', _turnId='notice-turn', _attemptId='notice-attempt')


def test_finish_ready_observation_is_read_only_repeatable_and_request_scoped(run, monkeypatch):
    r = run
    worker = ready(r)
    activate(r)
    stage = queued_stage(r, monkeypatch)
    args = report(r)
    before, calls = deepcopy(r.c.repo._load()[0]), list(r.calls)
    from lib.conversations.coordinator_tools import execute_coordinator_tool
    from lib.tools.result_value import tool_result_failure_verdict
    for _ in range(2):
        result = execute_coordinator_tool(r.task, 'finish_project_request', args)
        assert tool_result_failure_verdict(result) == 'error'
        failure = json.loads(result)
        shown = diagnostic(failure)
        assert shown == {'ready': [stage['id']], 'blocked': [], 'unknown': [],
                         'unfinished_workers': [{'assignmentId': worker['id'],
                                                 'requestAttemptId': 'coordinator-attempt',
                                                 'status': 'completed', 'review': None,
                                                 'disposition': 'completed_unreviewed'}],
                         'settled_failures': []}
        # Both the started Worker and the unborn stage block; the message says so.
        assert '2 of 2 rows block; this is the first' in failure['error']
        assert 'unregistered_intentions' not in failure['error']
        assert 'request_disposition' not in failure['error']
    assert r.c.repo._load()[0] == before and r.calls == calls
    assert not r.scheduled and not r.reports
    assert continuation.pre_park_witness(r.c.repo, before, 'other-request')['ready'] == []


@pytest.mark.parametrize('evidence', ['blocked', 'unavailable', 'ambiguous'])
def test_finish_distinguishes_known_blocked_from_unavailable(run, monkeypatch, evidence):
    r = run
    ready(r)
    activate(r)
    stage = queued_stage(r, monkeypatch)
    if evidence == 'blocked':
        monkeypatch.setattr(r.c.repo, 'dependency_states', lambda *a, **kw: [
            {'status': 'waiting_review', 'reason': 'review_required'}])
    else:
        from lib.project_dispatch.repository import ProjectDispatchError
        error = OSError('private unavailable detail') if evidence == 'unavailable' else ProjectDispatchError('private ambiguous detail')
        original = r.c.repo.validate_own

        def validate(binding, **kwargs):
            if binding['assignmentId'] == stage['id']:
                raise error
            return original(binding, **kwargs)

        monkeypatch.setattr(r.c.repo, 'validate_own', validate)
    before = deepcopy(r.c.repo._load()[0])
    result = r.call('finish_project_request', **report(r))
    shown = diagnostic(result)
    assert shown['ready'] == []
    assert shown['blocked'] == ([stage['id']] if evidence == 'blocked' else [])
    assert shown['unknown'] == ([] if evidence == 'blocked' else [stage['id']])
    assert 'private' not in result['error']
    assert r.c.repo._load()[0] == before


def test_board_only_linkage_stays_unknown(run):
    r = run
    ready(r)
    activate(r)
    from lib.conversations.coordinator_progress import CoordinatorTaskProgress
    progress = CoordinatorTaskProgress(7, '/project', client=r.c.client, bindings=r.c.binding,
        notify=lambda: None, clock=lambda: r.c.now[0], arm=lambda *a: None)
    progress.publish(
        {'owner': 7, 'projectPath': '/project', 'coordinatorId': 'coordinator', 'bindingRevision': 1},
        {'summary': 'Unregistered intention', 'tasks': [
            {'title': 'Board-only stage', 'status': 'pending',
             'blocker': {'kind': 'next_action', 'action': 'Draft the stage plan'}}]})
    shown = diagnostic(r.call('finish_project_request', **report(r)))
    assert shown['ready'] == shown['blocked'] == shown['unknown'] == []


@pytest.mark.parametrize('status,disposition', [('failed', 'failed_with_output'),
                                                ('completed', 'completed_unreviewed'),
                                                ('truncated', 'truncated_unreviewed')])
def test_refusal_names_the_started_worker_the_readiness_buckets_cannot_show(run, status, disposition):
    """A started Worker is outside every readiness bucket, so name it explicitly.

    Live case: a Worker's attempt settled ``failed`` with no review and no
    revocation. The finish gate refused (correctly), while ``ready``,
    ``blocked`` and ``unknown`` were all empty because the witness skips every
    row that has an execution; the refusal named no assignment at all. The row
    now also names its request and the readable disposition: this failed attempt
    produced an answer, so its lead must review or cancel it. A ``truncated``
    attempt is terminal too, so it must not read as ``in_flight``.
    """
    r = run
    worker = ready(r, status)
    activate(r)
    before, calls = deepcopy(r.c.repo._load()[0]), list(r.calls)
    result = r.call('finish_project_request', **report(r))
    shown = diagnostic(result)
    assert shown['ready'] == shown['blocked'] == shown['unknown'] == []
    assert shown['unfinished_workers'] == [{'assignmentId': worker['id'],
                                            'requestAttemptId': 'coordinator-attempt',
                                            'status': status, 'review': None,
                                            'disposition': disposition}]
    assert shown['settled_failures'] == []
    assert r.c.repo._load()[0] == before and r.calls == calls
    assert not r.scheduled and not r.reports


def test_refusal_drops_constant_and_consumerless_display_fields(run):
    """Only observations that can affect the verdict are rendered.

    ``unregistered_intentions`` was always the constant ``'unknown'`` and
    ``request_disposition`` had no consumer in the repository; both still
    appeared in the refusal, where two leads read them as causes. A field that
    cannot change the outcome is removed rather than annotated as informational:
    any label beside a refusal is read as causal.
    """
    r = run
    worker = ready(r, 'completed')
    activate(r)
    result = r.call('finish_project_request', **report(r))
    shown = diagnostic(result)
    assert set(shown) == {'ready', 'blocked', 'unknown',
                          'unfinished_workers', 'settled_failures'}
    assert 'unregistered_intentions' not in result['error']
    assert 'request_disposition' not in result['error']
    assert shown['unfinished_workers'][0]['assignmentId'] == worker['id']


def test_refusal_counts_every_blocking_row_and_names_the_first(run):
    """A later blocker is not hidden by an earlier accepted-but-undelivered row.

    Live confusion: the per-row loop stops at the first failing row, so an
    accepted result whose canonical delivery is missing masked a later
    unreviewed Worker. The reader fixed the later row and still saw the earlier
    refusal, concluding the fix had not taken. The refusal now places that first
    row in the whole set: ``N of M rows block; this is the first``.
    """
    r = run
    first = delegate(r)
    end(r, first, delivered=False)  # accepted below; canonical delivery missing
    second = delegate(r, 'second')
    end(r, second)  # completed, unreviewed
    assert r.wake() == []  # A live original human task owns follow-through.
    r.attempts['coordinator-attempt']['status'] = 'completed'
    assert r.wake() == ['accepted']
    activate(r)
    assert r.call('review_project_work', assignment_id=first['id'], result_revision=1,
                  decision='accept', note='Verified')['decision'] == 'accept'
    refused = r.call('finish_project_request', **report(r))
    assert refused['error'].startswith('Worker canonical delivery is not confirmed')
    assert ('2 of 2 rows block; this is the first '
            f'({first["id"]}, completed_accepted)') in refused['error']
    # Confirm the earlier row's delivery: the later unreviewed row is now the
    # first (and only) blocker, and the count says so instead of naming `first`.
    end(r, first)
    refused = r.call('finish_project_request', **report(r))
    shown = diagnostic(refused)
    assert [row['assignmentId'] for row in shown['unfinished_workers']] == [second['id']]
    assert ('1 of 2 rows block; this is the first '
            f'({second["id"]}, completed_unreviewed)') in refused['error']


@pytest.mark.parametrize('status,disposition', [
    ('pending', 'in_flight'), ('running', 'in_flight'),
    ('interrupted', 'interrupted'), ('truncated', 'truncated_unreviewed'),
    ('superseded', 'superseded_unreviewed'), ('unexpected', 'unknown_status')])
def test_attempt_status_labels_never_claim_terminal_work_is_in_flight(status, disposition):
    """The contract marks every status but pending/running terminal.

    A terminal or unknown attempt reported as ``in_flight`` claims a liveness it
    does not have; ``truncated`` was the first such label, and ``superseded``
    and unknown values had the same defect. The row still blocks either way.
    """
    assert continuation._worker_disposition(
        None, {}, {'id': 'row', 'review': {}}, {'status': status}) == disposition


def test_superseded_attempt_is_named_and_still_blocks_the_request(run):
    """A terminal superseded Worker is not reported as in flight, and still blocks."""
    r = run
    worker = ready(r, 'superseded')
    activate(r)
    before = deepcopy(r.c.repo._load()[0])
    shown = diagnostic(r.call('finish_project_request', **report(r)))
    assert shown['unfinished_workers'] == [{'assignmentId': worker['id'],
                                            'requestAttemptId': 'coordinator-attempt',
                                            'status': 'superseded', 'review': None,
                                            'disposition': 'superseded_unreviewed'}]
    assert r.c.repo._load()[0] == before


def test_failed_attempt_without_output_settles_and_the_request_closes(run):
    """A terminally failed attempt with no result is settled work, not a blocker.

    Its Turn carries no answer text and it has no publication, so there is
    nothing to review and nothing to deliver: refusing forever left the request
    unclosable because no review can ever be recorded for a failed attempt.
    """
    r = run
    worker = failed_without_output(r)
    activate(r)
    done = r.call('finish_project_request', **report(r))
    assert done['reason'] == 'complete', done
    assert 'live_workers' not in done
    assert r.c.repo.read(worker['id'])['review'] is None, 'the rule must not invent an accept'
    assert [row['sourceAttemptId'] for row in r.c.repo._load()[0]['coordinatorSettlements']] == [
        'coordinator-attempt']


def test_failed_attempt_with_partial_output_keeps_blocking(run):
    """A failed attempt that produced answer text stays its lead's to review or cancel."""
    r = run
    worker = ready(r, 'failed')
    activate(r)
    before = deepcopy(r.c.repo._load()[0])
    result = r.call('finish_project_request', **report(r))
    shown = diagnostic(result)
    assert shown['unfinished_workers'] == [{'assignmentId': worker['id'],
                                            'requestAttemptId': 'coordinator-attempt',
                                            'status': 'failed', 'review': None,
                                            'disposition': 'failed_with_output'}]
    assert shown['settled_failures'] == []
    assert r.c.repo._load()[0] == before
    # The lead's own action resolves it; the request then closes.
    r.call('cancel_project_work', assignment_id=worker['id'])
    assert r.call('finish_project_request', **report(r))['reason'] == 'complete'


def test_completed_result_without_an_accept_keeps_blocking(run):
    """The same gate still refuses a completed, unreviewed result (nothing is written off)."""
    r = run
    worker = ready(r, 'completed')
    activate(r)
    shown = diagnostic(r.call('finish_project_request', **report(r)))
    assert shown['unfinished_workers'][0]['disposition'] == 'completed_unreviewed'
    assert r.c.repo.read(worker['id'])['review'] is None
    r.call('review_project_work', assignment_id=worker['id'], result_revision=1,
           decision='accept', note='Verified')
    assert r.call('finish_project_request', **report(r))['reason'] == 'complete'


def test_rework_superseded_by_an_accepted_successor_is_settled(run):
    """A rework can never become an accept; its accepted successor is its outcome.

    Live case: four completed assignments kept a ``rework`` review after their
    repaired successors were accepted. The gate read the old row's own decision
    forever, so the request could never close even though nothing was left to
    review or deliver. The successor's accept now settles the reworked row; the
    review itself is never rewritten and the successor still passes the exact
    result and canonical-delivery checks.
    """
    r = run
    worker = delegate(r)
    end(r, worker)
    rework(r, worker)
    successor = repair(r, worker)
    end(r, r.c.repo.read(successor), 'completed')
    accepted = r.call('review_project_work', assignment_id=successor, result_revision=1,
                      decision='accept', note='Verified')
    assert accepted['decision'] == 'accept'
    settle_request(r)
    before = deepcopy(r.c.repo._load()[0])
    done = r.call('finish_project_request', **report(r))
    assert done['reason'] == 'complete', done
    assert done['sourceAttemptId'] == 'coordinator-attempt'
    assert 'live_workers' not in done
    assert r.c.repo.read(worker['id'])['review']['decision'] == 'rework'
    assert r.c.repo._load()[0]['coordinatorSettlements'][0]['reason'] == 'complete'
    assert not before.get('coordinatorSettlements')


@pytest.mark.parametrize('successor', ['none', 'unreviewed', 'reworked'])
def test_rework_not_ended_in_an_accepted_result_keeps_blocking(run, successor):
    """Only an accepted successor settles a rework; every other successor still blocks."""
    r = run
    worker = delegate(r)
    end(r, worker)
    rework(r, worker)
    if successor != 'none':
        repaired = repair(r, worker)
        end(r, r.c.repo.read(repaired), 'completed')
        if successor == 'reworked':
            rework(r, r.c.repo.read(repaired), 'Superseded again')
    settle_request(r)
    before = deepcopy(r.c.repo._load()[0])
    shown = diagnostic(r.call('finish_project_request', **report(r)))
    assert shown['unfinished_workers'][0]['assignmentId'] == worker['id']
    assert shown['unfinished_workers'][0]['disposition'] == 'review_not_accepted'
    assert r.c.repo._load()[0] == before


def test_finish_from_a_turn_without_its_own_request_closes_a_cancelled_request(run):
    """Every assignment cancelled is zero live work, not a missing delegated request.

    Live case: after the last superseded assignments were cancelled, the
    Coordinator called finish from a project-message wake Turn. That Turn has no
    request account, so the old fallback keyed the request on the wake's own
    attempt, found no assignment and refused ``Finish requires an existing
    delegated request`` forever. The finish now closes the conversation's most
    recent delegated request and reports the zero live scope.
    """
    r = run
    workers = [delegate(r), delegate(r, 'second')]
    for row in workers:
        end(r, row)
        assert r.call('cancel_project_work', assignment_id=row['id'])['revoked'] is True
    notice_turn(r)
    done = r.call('finish_project_request', **report(r))
    assert done['reason'] == 'complete', done
    assert (done['live_workers'], done['cancelled_workers']) == (0, 2)
    assert done['sourceAttemptId'] == 'coordinator-attempt'
    assert done['attemptId'] == 'notice-attempt'
    assert [row['sourceAttemptId'] for row in r.c.repo._load()[0]['coordinatorSettlements']] == [
        'coordinator-attempt']


def test_a_delivery_report_immediately_before_finish_satisfies_the_durable_report(run):
    """A ``kind=delivery`` report published right before the call is the required report.

    Live sequence: after a progress report was refused and a delivery report was
    published with no intervening tool call, the very next finish moved past the
    report check (and failed on the request binding instead). Pin that shape:
    same Turn, one delivery report, then finish.
    """
    r = run
    worker = delegate(r)
    end(r, worker)
    r.call('cancel_project_work', assignment_id=worker['id'])
    notice_turn(r)
    args = report(r)  # the only call between this Turn's start and the finish below
    assert args == {'report_turn_id': 'human-report', 'outcome': 'complete'}
    assert r.turns['human-report']['kind'] == 'coordinator_report.delivery'
    done = r.call('finish_project_request', **args)
    assert done['reason'] == 'complete', done
    assert done['reportTurnId'] == 'human-report'


def test_a_progress_report_does_not_satisfy_the_durable_report(run):
    """A progress report is not the durable report a complete finish requires."""
    r = run
    worker = delegate(r)
    end(r, worker)
    r.call('cancel_project_work', assignment_id=worker['id'])
    notice_turn(r)
    args = report(r)
    r.turns['human-report']['kind'] = 'coordinator_report.progress'
    before = deepcopy(r.c.repo._load()[0])
    out = r.call('finish_project_request', **args)
    assert out['error'] == 'Finish requires a durable report for the human in this request'
    assert out['execution_started'] is False
    assert r.c.repo._load()[0] == before


def test_finish_with_no_delegation_at_all_still_refuses(run):
    """A conversation that never delegated has no request to close: the call is wrong."""
    r = run
    before = deepcopy(r.c.repo._load()[0])
    result = r.call('finish_project_request', **report(r))
    assert result['error'] == 'Finish requires an existing delegated request'
    assert result['execution_started'] is False
    assert r.c.repo._load()[0] == before


def test_diagnostic_reads_settled_failure_and_blocking_worker_apart(run):
    """Each unfinished Worker names its own disposition, so the refusal says what to do."""
    r = run
    unreviewed = delegate(r)
    end(r, unreviewed)
    settled = delegate(r, 'second')
    end(r, settled, 'failed', delivered=False)
    r.turns[settled['execution']['turnId']]['projection'] = {}
    assert r.wake() == []  # A live original human task owns follow-through.
    r.attempts['coordinator-attempt']['status'] = 'completed'
    assert r.wake() == ['accepted']
    activate(r)
    shown = diagnostic(r.call('finish_project_request', **report(r)))
    assert [row['disposition'] for row in shown['unfinished_workers']] == ['completed_unreviewed']
    assert shown['unfinished_workers'][0]['assignmentId'] == unreviewed['id']
    assert shown['settled_failures'] == [{'assignmentId': settled['id'],
                                          'requestAttemptId': 'coordinator-attempt',
                                          'status': 'failed', 'review': None,
                                          'disposition': 'failed_no_output'}]
    r.call('review_project_work', assignment_id=unreviewed['id'], result_revision=1,
           decision='accept', note='Verified')
    assert r.call('finish_project_request', **report(r))['reason'] == 'complete'


@pytest.mark.parametrize('cancelled', [True, False])
def test_another_requests_failure_never_blocks_this_requests_finish(run, cancelled):
    """A failure belongs to the request that dispatched it, and never resurfaces here.

    Lead A's failed Worker (with output) is withdrawn by A in the cancelled case
    and left open in the other; either way it is not this request's work. A
    withdrawn grant is permanent, so A's cancelled row can appear neither in
    ``unfinished_workers`` nor in ``settled_failures`` of B's refusal.
    """
    r = run
    earlier = delegate(r)  # Request A: its attempt fails and produces an answer.
    end(r, earlier, 'failed')
    if cancelled:
        r.call('cancel_project_work', assignment_id=earlier['id'])
        assert r.c.repo.read(earlier['id'])['grant']['revoked'] is True
    next_human_attempt(r, new_input=True)  # Request B: the owner's next message.
    current = delegate(r, 'current-request')
    end(r, current)
    shown = diagnostic(r.call('finish_project_request', **report(r)))
    assert [row['assignmentId'] for row in shown['unfinished_workers']] == [current['id']]
    assert shown['settled_failures'] == []
    assert earlier['id'] not in json.dumps(shown)
    r.call('review_project_work', assignment_id=current['id'], result_revision=1,
           decision='accept', note='Verified')
    assert r.call('finish_project_request', **report(r))['reason'] == 'complete'


def test_cancelled_worker_never_appears_in_the_refusal_of_its_own_request(run):
    """A withdrawn grant is settled work: no bucket, no unfinished entry, no failure."""
    r = run
    withdrawn = delegate(r)
    end(r, withdrawn, 'failed', delivered=False)
    r.turns[withdrawn['execution']['turnId']]['projection'] = {}
    r.call('cancel_project_work', assignment_id=withdrawn['id'])
    assert r.c.repo.read(withdrawn['id'])['grant']['revoked'] is True
    blocking = delegate(r, 'blocking')
    end(r, blocking)
    assert r.wake() == []  # A live original human task owns follow-through.
    r.attempts['coordinator-attempt']['status'] = 'completed'
    assert r.wake() == ['accepted']
    activate(r)
    shown = diagnostic(r.call('finish_project_request', **report(r)))
    assert [row['assignmentId'] for row in shown['unfinished_workers']] == [blocking['id']]
    assert shown['settled_failures'] == []
    assert withdrawn['id'] not in json.dumps(shown)


def test_withdrawing_the_named_worker_is_what_lets_the_request_close(run):
    r = run
    worker = ready(r, 'failed')
    activate(r)
    shown = diagnostic(r.call('finish_project_request', **report(r)))
    assert shown['unfinished_workers'] == [{'assignmentId': worker['id'],
                                            'requestAttemptId': 'coordinator-attempt',
                                            'status': 'failed', 'review': None,
                                            'disposition': 'failed_with_output'}]
    r.call('cancel_project_work', assignment_id=worker['id'])
    assert r.c.repo.read(worker['id'])['grant']['revoked'] is True
    done = r.call('finish_project_request', **report(r))
    assert done['reason'] == 'complete'


def test_observation_does_not_consume_independent_result_wake(run, monkeypatch):
    r = run
    first = delegate(r)
    stage = queued_stage(r, monkeypatch)
    end(r, first)
    shown = diagnostic(r.call('finish_project_request', **report(r)))
    assert shown['ready'] == [stage['id']]
    r.attempts['coordinator-attempt']['status'] = 'completed'
    assert r.wake() == ['accepted']
    assert len(controls(r)) == 1
    assert r.c.repo.read(stage['id'])['execution'] is None


def test_needs_user_does_not_read_diagnostic_or_change_existing_settlement(run, monkeypatch):
    r = run
    ready(r)
    activate(r)
    queued_stage(r, monkeypatch)
    monkeypatch.setattr(continuation, 'pre_park_witness', lambda *a: pytest.fail('needs_user diagnostic'))
    result = r.call('finish_project_request', **report(r, 'blocked'))
    assert result['reason'] == 'needs_user', result


@pytest.mark.parametrize('phase', ['waiting_review', 'waiting_delivery', 'ready', 'unknown'])
def test_exact_registered_dependency_evidence_in_finish_response(run, phase):
    r = run
    first = delegate(r)
    end(r, first)
    checkpoint = 'a' * 40
    workspace = r.workspaces[first['execution']['taskId']]
    workspace['checkpoint_sha'] = checkpoint
    workspace['origin']['delivery']['checkpointSha'] = checkpoint
    request = deepcopy(first['request'])
    request['dependencies'] = [{'assignmentId': first['id'], 'grantRevision': 1,
                                'resultRevision': 1, 'checkpointSha': checkpoint}]
    stage = r.c.repo.authorize_from_coordinator(request, task=r.task, command_id='registered-dependent')
    from lib.project_dispatch.delegation import review_worker
    if phase != 'waiting_review':
        review_worker(r.c.repo, r.task, {'assignment_id': first['id'], 'decision': 'accept',
            'note': 'Verified', 'result_revision': 1,
            **({'checkpoint_sha': checkpoint} if phase in ('ready', 'unknown') else {})})
    if phase == 'unknown':
        r.workspaces.pop(first['execution']['taskId'])
    assert r.c.repo.dependency_states(stage)[0]['status'] == phase
    args = report(r)
    before = deepcopy(r.c.repo._load()[0])
    if phase == 'unknown':
        # The earlier canonical-delivery refusal keeps its original precedence.
        result = r.call('finish_project_request', **args)
        assert result['error'].startswith('Worker canonical delivery is not confirmed')
        assert '2 of 2 rows block; this is the first' in result['error']
        shown = continuation.pre_park_witness(r.c.repo, before, 'coordinator-attempt')
    else:
        shown = diagnostic(r.call('finish_project_request', **args))
    bucket = 'blocked' if phase.startswith('waiting') else phase
    assert shown[bucket] == [stage['id']]
    assert r.c.repo._load()[0] == before


def test_allowed_complete_and_settlement_replay_never_read_diagnostic(run, monkeypatch):
    r = run
    first = ready(r)
    activate(r)
    reviewed = r.call('review_project_work', assignment_id=first['id'], result_revision=1,
                      decision='accept', note='Verified')
    assert reviewed['decision'] == 'accept'
    monkeypatch.setattr(continuation, 'pre_park_witness', lambda *a: pytest.fail('allowed diagnostic'))
    args = report(r)
    done = r.call('finish_project_request', **args)
    assert done['reason'] == 'complete'
    before = deepcopy(r.c.repo._load()[0])
    assert r.call('finish_project_request', **args) == done
    refused = r.call('finish_project_request', **report(r, 'blocked'))
    assert refused['error'] == 'Coordinator settlement receipt is immutable'
    assert r.c.repo._load()[0] == before


def test_snapshot_excludes_other_request_ids(run, monkeypatch):
    r = run
    stage = queued_stage(r, monkeypatch)
    value = deepcopy(r.c.repo._load()[0])
    foreign = deepcopy(next(row for row in value['assignments'] if row['id'] == stage['id']))
    foreign['id'] = 'other-request-assignment'
    foreign['request']['delegation']['attemptId'] = 'other-request'
    value['assignments'].append(foreign)
    shown = continuation.pre_park_witness(r.c.repo, value, 'coordinator-attempt')
    assert shown['ready'] == [stage['id']]
    assert foreign['id'] not in json.dumps(shown)


@pytest.mark.parametrize('withdrawal', ['revoked', 'stopped'])
def test_withdrawn_prerequisite_and_unavailable_sibling_keep_distinct_finish_outcomes(run, monkeypatch, withdrawal):
    r = run
    revoked = delegate(r, 'prerequisite-revoked')
    unavailable = delegate(r, 'prerequisite-unavailable')
    children = []
    for parent in (revoked, unavailable):
        end(r, parent)
        checkpoint = 'b' * 40
        workspace = r.workspaces[parent['execution']['taskId']]
        workspace['checkpoint_sha'] = checkpoint
        workspace['origin']['delivery']['checkpointSha'] = checkpoint
        request = deepcopy(parent['request'])
        request['dependencies'] = [{'assignmentId': parent['id'], 'grantRevision': 1,
                                    'resultRevision': 1, 'checkpointSha': checkpoint}]
        children.append(r.c.repo.authorize_from_coordinator(
            request, task=r.task, command_id='dependent-' + parent['id']))
    if withdrawal == 'revoked':
        r.c.repo.revoke(revoked['id'], expected_revision=1)
    else:
        from lib.project_dispatch.repository import record_stop
        record_stop(7, revoked['request']['recipientId'], 1001, client=r.c.client)
    r.workspaces.pop(unavailable['execution']['taskId'])
    ready_sibling = queued_stage(r, monkeypatch, 'ready-sibling')
    assert r.c.repo.dependency_states(children[0])[0]['reason'] == withdrawal
    assert r.c.repo.dependency_states(children[1])[0]['status'] == 'unknown'
    args = report(r)
    before, calls = deepcopy(r.c.repo._load()[0]), list(r.calls)
    shown = diagnostic(r.call('finish_project_request', **args))
    assert shown['blocked'] == [children[0]['id']]
    assert shown['unknown'] == [children[1]['id']]
    assert shown['ready'] == [ready_sibling['id']]
    assert r.c.repo._load()[0] == before and r.calls == calls
    assert not r.scheduled and not r.reports


@pytest.mark.parametrize('reason,bucket', [
    ('revoked', 'blocked'), ('stopped', 'blocked'),
    ('scope_changed', 'unknown'), ('result_changed', 'unknown'),
    ('unsupported_reason', 'unknown'),
])
def test_invalid_dependency_reasons_are_not_blanket_blocked(run, monkeypatch, reason, bucket):
    r = run
    ready(r)
    activate(r)
    stage = queued_stage(r, monkeypatch)
    original = r.c.repo.dependency_states

    def dependency_states(row, **kwargs):
        if row['id'] == stage['id']:
            return [{'status': 'invalid', 'reason': reason}]
        return original(row, **kwargs)

    monkeypatch.setattr(r.c.repo, 'dependency_states', dependency_states)
    before = deepcopy(r.c.repo._load()[0])
    shown = diagnostic(r.call('finish_project_request', **report(r)))
    assert shown[bucket] == [stage['id']]
    assert shown['unknown' if bucket == 'blocked' else 'blocked'] == []
    assert shown['ready'] == [] and r.c.repo._load()[0] == before


@pytest.mark.parametrize('ancestor', ['revoked', 'stopped', 'unavailable', 'ambiguous'])
def test_rejected_intermediate_cannot_mask_transitive_withdrawal(run, ancestor):
    r = run
    first = delegate(r, 'ancestor')
    end(r, first)
    checkpoint = 'c' * 40
    from lib.project_dispatch.delegation import review_worker

    def pin_workspace(row):
        workspace = r.workspaces[row['execution']['taskId']]
        workspace['checkpoint_sha'] = checkpoint
        workspace['origin']['delivery']['checkpointSha'] = checkpoint

    def child(parent, key):
        request = deepcopy(parent['request'])
        recipient = 'recipient-' + key
        r.c.conversations.rows[recipient] = {'user_id': 7, 'settings': {'projectPath': '/project'}}
        request['recipientId'] = recipient
        request['dependencies'] = [{'assignmentId': parent['id'], 'grantRevision': 1,
                                    'resultRevision': 1, 'checkpointSha': checkpoint}]
        return r.c.repo.authorize_from_coordinator(request, task=r.task, command_id=key)

    pin_workspace(first)
    review_worker(r.c.repo, r.task, {'assignment_id': first['id'], 'decision': 'accept',
        'note': 'Verified', 'result_revision': 1, 'checkpoint_sha': checkpoint})
    middle = child(first, 'middle')
    assert r.service.dispatch_authorized(r.c.repo.admission(middle['id']))['dispatch'] == 'accepted'
    middle = r.c.repo.read(middle['id'])
    end(r, middle)
    pin_workspace(middle)
    last = child(middle, 'last')
    review_worker(r.c.repo, r.task, {'assignment_id': middle['id'], 'decision': 'reject',
        'note': 'Rejected', 'result_revision': 1})
    if ancestor == 'revoked':
        r.c.repo.revoke(first['id'], expected_revision=1)
    elif ancestor == 'stopped':
        from lib.project_dispatch.repository import record_stop
        record_stop(7, first['request']['recipientId'], 1001, client=r.c.client)
    elif ancestor == 'unavailable':
        r.workspaces.pop(first['execution']['taskId'])
    else:
        r.turns[first['execution']['turnId']]['projectionRevision'] = 2
    assert r.c.repo.dependency_states(last)[0]['reason'] == 'review_rejected'
    args = report(r)
    before, calls = deepcopy(r.c.repo._load()[0]), list(r.calls)
    if ancestor in ('revoked', 'stopped'):
        shown = diagnostic(r.call('finish_project_request', **args))
    else:
        # The earlier parent's exact-result/delivery refusal retains precedence.
        shown = continuation.pre_park_witness(r.c.repo, before, 'coordinator-attempt')
    bucket = 'blocked' if ancestor in ('revoked', 'stopped') else 'unknown'
    assert shown[bucket] == [last['id']]
    assert shown['unknown' if bucket == 'blocked' else 'blocked'] == []
    assert shown['ready'] == []
    assert r.c.repo._load()[0] == before and r.calls == calls
