"""Physical exit survives transport completion loss without replaying effects."""
from copy import deepcopy
import json
import os
import subprocess
import sys
import threading
import uuid
from contextlib import contextmanager

import pytest

from tests.conversation import test_durable_attempt_execution as execution

claimed = execution.claimed

pytest_plugins = ('tests.support.semantic_authorities',)
pytestmark = pytest.mark.api


@pytest.fixture
def process_witness():
    environment = dict(os.environ)
    environment.pop('LD_LIBRARY_PATH', None)
    process = subprocess.Popen([sys.executable, '-u', '-c',
        'import json,signal; from lib.process_owner import process_owner; '
        'print(json.dumps(process_owner()),flush=True); signal.pause()'],
        env=environment, stdout=subprocess.PIPE, text=True)
    witness = json.loads(process.stdout.readline())
    try:
        yield process, witness
    finally:
        if process.poll() is None:
            process.kill()
        process.wait()
        process.stdout.close()


def enter(claimed, witness):
    from lib import turn_lifecycle as turns
    context, pair, _, owner = claimed
    turns.mark_task_started(pair['attempt']['attemptId'], context.claim.task_id,
        user_id=owner, worker_claim=context.publication_claim(), worker_process=witness)


def test_interrupted_attempt_with_error_result_settles_its_joined_worker_once(
        claimed, monkeypatch):
    """An interrupted Turn's error envelope does not make its result nonterminal.

    The task carrier records the execution's physical ``error`` outcome while
    the Turn's interruption reason owns its public ``interrupted`` verdict.
    Both terminal receipts are valid for the same immutable Attempt entry.
    """
    import time
    from lib import turn_lifecycle as turns
    from lib.conversation_sync.worker_execution import conversation_registration
    from lib.durable_worker import (
        StorageWorkerJobStore, SynchronousWorkerRunner, WorkerJobSuspension,
    )
    from lib.error_envelope import make_envelope
    from lib.storage.generated_worker_job_contract import WORKER_EXECUTION_EXIT_KEY
    from lib.task_replay.task_result_checkpoint_contract import TASK_RESULT_CHECKPOINT_GUARD_CONTRACT
    context, pair, factory, owner = claimed
    enter(claimed, None)
    carrier = {'id': context.claim.task_id, 'convId': pair['turn']['conversationId'],
        '_attemptId': pair['attempt']['attemptId'], '_turnId': pair['turn']['turnId'],
        '_userId': owner, '_conversationWorkerContext': context,
        'config': {}, 'status': 'error', 'finishReason': 'error',
        'aborted': True, '_abort_reason': 'server_shutdown',
        'error': make_envelope('internal', detail='interrupted execution failure')}
    turns.record_task_event(carrier, {'type': 'aborted', 'error': carrier['error']})
    attempt = turns.get_attempt(pair['attempt']['attemptId'], user_id=owner,
                                include_execution_config=True)
    assert attempt['status'] == 'interrupted'
    metadata = {'attemptId': attempt['attemptId'], 'turnId': attempt['turnId'],
                'usageComplete': True}
    from lib.conversation_sync.worker_recovery import _receipt
    metadata[WORKER_EXECUTION_EXIT_KEY] = _receipt(attempt, 'joined')
    factory(write=True).command('task_results.checkpoint', {
        'key': context.claim.task_id, 'expected_version': 0,
        'guard_contract': TASK_RESULT_CHECKPOINT_GUARD_CONTRACT, 'require_parent': True,
        'worker_claim': context.publication_claim(), 'value': {
            'task_id': context.claim.task_id, 'conv_id': pair['turn']['conversationId'],
            'user_id': owner, 'status': 'error', 'error': json.dumps(carrier['error']),
            'metadata': json.dumps(metadata)}}, 'interrupted-error-result')
    store = StorageWorkerJobStore(client_factory=factory)
    now_ms = time.time_ns() // 1_000_000
    assert store.defer(context.claim, now_ms=now_ms, outcome=WorkerJobSuspension(
        available_at_ms=now_ms, replay_cursor=context.replay_cursor),
        observed_cancel_sequence=0)['ok'] is True
    monkeypatch.setattr('lib.conversation_sync.task_start.start_conversation_attempt_executor',
                        lambda *a, **kw: pytest.fail('settled interrupted effects were replayed'))
    runner = SynchronousWorkerRunner(worker_id='interrupted-error-result-runner', store=store,
                                     registrations=[conversation_registration()])
    assert runner.run_once().state == 'failed'
    job = factory().query('worker_job.get', {'task_id': context.claim.task_id, 'user_id': owner})
    assert job['status'] == 'failed'
    assert job['resultRef'] == context.claim.task_id
    assert job['error'] == {}
    assert runner.run_once().state == 'idle'


def test_dead_worker_preserves_output_and_unknown_accounting_without_replay(
        claimed, process_witness, monkeypatch):
    from lib import turn_lifecycle as turns
    from lib.conversation_sync.worker_execution import execute_claimed_attempt
    from lib.durable_worker import WorkerDomainSettlementUnknown
    context, pair, factory, owner = claimed
    process, witness = process_witness
    enter(claimed, witness)
    monkeypatch.setattr('lib.conversation_sync.task_start.start_conversation_attempt_executor',
                        lambda *a, **kw: pytest.fail('unknown effects were replayed'))
    with pytest.raises(WorkerDomainSettlementUnknown):
        execute_claimed_attempt(context, context.claim.payload)
    # A real process incarnation, rather than a fabricated PID, is killed.
    process.kill()
    process.wait()
    resumed, resumes = _watch_recovered_resume(monkeypatch)
    outcome = execute_claimed_attempt(context, context.claim.payload)
    assert outcome.status == 'failed'
    attempt = turns.get_attempt(pair['attempt']['attemptId'], user_id=owner)
    assert attempt['status'] == 'interrupted'
    turn = turns.get_turn(pair['turn']['conversationId'], pair['turn']['turnId'], user_id=owner)
    assert turn['projection']['content'] == pair['turn']['projection']['content']
    assert turn['settlement']['cause'] == 'server_restart'
    # No call was cut off mid-effect: it settles like the graceful quiesce, resumable.
    assert turn['settlement'].get('error') is None
    # B7: the process died before the Attempt produced anything; the restart's own
    # interruption still resumes from the Turn's input, never by Regenerate alone.
    assert not (turn['projection'].get('content') or turn['projection'].get('thinking')
                or turn['projection'].get('toolRounds'))
    assert [option['operation'] for option in turn['settlement']['resumeOptions']] == [
        'continue', 'regenerate']
    # ... and the serving process's settlement drain hands it to restart resume.
    assert resumed.wait(30) and resumes == [(owner, pair['turn']['conversationId'],
                                             pair['turn']['turnId'], pair['attempt']['attemptId'])]
    result = factory().query('task_results.replay_get', {
        'key': context.claim.task_id, 'user_id': owner, 'include_metadata': True})
    # Its usage stays unknown: the dead process never reported it.
    assert result['metadata']['usageComplete'] is False
    assert execute_claimed_attempt(context, context.claim.payload) == outcome


def test_a_moved_host_settles_the_attempt_its_retired_host_recorded_as_exited(
        claimed, process_witness, monkeypatch, tmp_path):
    """2026-11-16 host move (coordinator-4950501b, attempt 5234bf17): the old host's
    manager joined its execution host's exit, but the successor host could not observe
    that kernel, so recovery refused on every claim and the Turn stayed running."""
    import lib.process_owner as owners
    from lib import turn_lifecycle as turns
    from lib.conversation_sync.worker_execution import execute_claimed_attempt
    from lib.durable_worker import WorkerDomainSettlementUnknown
    context, pair, factory, owner = claimed
    process, witness = process_witness
    here = owners.process_owner()
    retired = {**witness, 'host': 'retired-host'}
    enter(claimed, retired)
    monkeypatch.setattr(owners, 'exit_evidence_dir', lambda: str(tmp_path))
    monkeypatch.setattr('lib.conversation_sync.task_start.start_conversation_attempt_executor',
                        lambda *a, **kw: pytest.fail('unknown effects were replayed'))
    process.kill()
    process.wait()
    with pytest.raises(WorkerDomainSettlementUnknown):
        execute_claimed_attempt(context, context.claim.payload)
    with monkeypatch.context() as on_retired_host:
        on_retired_host.setattr(owners, 'process_owner', lambda: {**here, 'host': 'retired-host'})
        owners.record_exit(retired, str(tmp_path))
    resumed, resumes = _watch_recovered_resume(monkeypatch)
    outcome = execute_claimed_attempt(context, context.claim.payload)
    assert outcome.status == 'failed'
    turn = turns.get_turn(pair['turn']['conversationId'], pair['turn']['turnId'], user_id=owner)
    assert (turn['status'], turn['settlement']['cause']) == ('interrupted', 'server_restart')
    assert resumed.wait(30) and resumes == [(owner, pair['turn']['conversationId'],
                                             pair['turn']['turnId'], pair['attempt']['attemptId'])]


def test_stop_settles_an_attempt_whose_host_handed_off_the_serving_lock(
        claimed, process_witness, monkeypatch, tmp_path):
    """Owner report 2026-11-16: after the move even Stop could not end the Turn the
    old host entered, and that host's exit was never recorded. Taking over the lock
    the old host named retires that host, so the next claim settles the Stop."""
    import logging
    import lib.process_owner as owners
    from lib import turn_lifecycle as turns
    from lib.conversation_sync.worker_execution import cancel_claimed_attempt
    from lib.durable_worker import StorageWorkerJobStore, WorkerDomainSettlementUnknown
    from lib.server_boot.lock import _acquire_instance_lock
    context, pair, factory, owner = claimed
    process, witness = process_witness
    enter(claimed, {**witness, 'host': 'retired-host'})
    process.kill()
    process.wait()
    monkeypatch.setattr(owners, 'exit_evidence_dir', lambda: str(tmp_path / 'process-exits'))
    monkeypatch.setattr('lib.conversation_sync.task_start.start_conversation_attempt_executor',
                        lambda *a, **kw: pytest.fail('unknown effects were replayed'))
    turns.abort_attempt(pair['attempt']['attemptId'], user_id=owner, withdraw_dispatch=False)
    context.observe_claim_state(StorageWorkerJobStore(client_factory=factory).claim_state(
        context.claim, now_ms=1))
    assert context.cancellation_requested
    with pytest.raises(WorkerDomainSettlementUnknown):
        cancel_claimed_attempt(context, context.claim.payload)
    assert turns.get_attempt(pair['attempt']['attemptId'], user_id=owner)['status'] == 'running'
    lock = tmp_path / '.server.lock'
    lock.write_text('2797781@retired-host\n')
    ok, fd = _acquire_instance_lock(str(lock), logging.getLogger(__name__))
    fd.close()
    assert ok
    cancel_claimed_attempt(context, context.claim.payload)
    turn = turns.get_turn(pair['turn']['conversationId'], pair['turn']['turnId'], user_id=owner)
    # As for a dead local process: the owner's Stop ends it. It ran no call, so
    # nothing is unknown: it settles as that Stop, never 'failed, outcome unknown'
    # (audit 2026-11-18 P3: attempt 5234bf17 settled failed, Regenerate alone).
    settlement = turn['settlement']
    assert (turn['status'], settlement['cause']) == ('interrupted', 'user_abort')
    assert settlement.get('error') is None, settlement.get('error')


def test_a_stop_reaching_a_dead_execution_names_only_its_cut_call(
        claimed, process_witness, monkeypatch):
    """A Stop that reached an execution whose owner had already died settles as
    that Stop, from the same cut-call decision as a restart: a call cut off
    mid-effect is named for review; nothing is resumed or replayed."""
    from lib import turn_lifecycle as turns
    from lib.conversation_sync.worker_execution import cancel_claimed_attempt
    from lib.conversations import restart_resume
    from lib.durable_worker import StorageWorkerJobStore
    context, pair, factory, owner = claimed
    process, witness = process_witness
    enter(claimed, witness)
    _in_worker_worktree(monkeypatch)
    row, review = deepcopy(_INTERRUPTED_CALLS['cut_off'])
    assert review
    row.update(roundNum=1, llmRound=0, toolArgs=row.get('toolArgs', '{}'))
    row['executionEffect'].update(operationId=uuid.uuid4().hex, scope='attempt')
    carrier = {'id': context.claim.task_id, 'convId': pair['turn']['conversationId'],
               '_attemptId': pair['attempt']['attemptId'], '_turnId': pair['turn']['turnId'],
               '_userId': owner, '_conversationWorkerContext': context, 'config': {},
               'status': 'running', 'content': '', 'toolRounds': [row]}
    turns.record_task_event(carrier, {'type': 'delta', 'content': 'working'})
    process.kill()
    process.wait()
    monkeypatch.setattr('lib.conversation_sync.task_start.start_conversation_attempt_executor',
                        lambda *a, **kw: pytest.fail('interrupted effects were replayed'))
    resumed, resumes = _watch_recovered_resume(monkeypatch)
    turns.abort_attempt(pair['attempt']['attemptId'], user_id=owner, withdraw_dispatch=False)
    context.observe_claim_state(StorageWorkerJobStore(client_factory=factory).claim_state(
        context.claim, now_ms=1))
    assert cancel_claimed_attempt(context, context.claim.payload).status == 'cancelled'
    turn = turns.get_turn(pair['turn']['conversationId'], pair['turn']['turnId'], user_id=owner)
    settlement = turn['settlement']
    assert (turn['status'], settlement['cause']) == ('interrupted', 'user_abort')
    error = settlement['error']
    assert error['code'] == 'worker_effect_outcome_unknown'
    assert error['unknownEffects'] == [{'toolName': 'run_command', 'toolCallId': 'call-write',
                                        'operationId': row['executionEffect']['operationId']}]
    assert restart_resume.unknown_effects_to_review(turn) == error['unknownEffects']
    assert not resumed.wait(1) and resumes == []


def test_the_serving_process_runs_dispatch_recovery_for_an_attempt_a_dead_process_left(
        claimed, process_witness, monkeypatch):
    """FORENSICS item 5 (2026-11-11, NDP request attempt e11ce7a7): the stopping process
    could not write its quiesce record while storage was fenced, and the durable worker of
    the NEW process settled the Attempt stamped ``server_shutdown``. Its settlement drain
    read that stamp as 'this process is stopping' and skipped dispatch recovery, so
    Coordinator recovery (resume_source) never ran and the request waited 37 minutes for
    a Router forward. A serving process drains the settlement it records."""
    from lib import turn_lifecycle as turns
    from lib.conversation_sync.worker_execution import execute_claimed_attempt
    from lib.project_dispatch import recovery
    context, pair, factory, owner = claimed
    process, witness = process_witness
    enter(claimed, witness)
    process.kill()
    process.wait()
    monkeypatch.setattr('lib.conversation_sync.task_start.start_conversation_attempt_executor',
                        lambda *a, **kw: pytest.fail('interrupted effects were replayed'))
    resumed, resumes = _watch_recovered_resume(monkeypatch)
    recovered, calls = threading.Event(), []

    def recover_conversation_dispatch(conversation_id, **kwargs):
        calls.append((conversation_id, kwargs))
        recovered.set()
    monkeypatch.setattr(recovery, 'recover_conversation_dispatch', recover_conversation_dispatch)

    execute_claimed_attempt(context, context.claim.payload)
    turn = turns.get_turn(pair['turn']['conversationId'], pair['turn']['turnId'], user_id=owner)
    assert (turn['status'], turn['settlement']['cause']) == ('interrupted', 'server_restart')
    assert recovered.wait(30), 'the settlement drain never ran dispatch recovery'
    assert calls == [(pair['turn']['conversationId'], {'user_id': owner})]
    # A Turn no dispatch grant runs (an owner chat, a Router Turn) resumes by the
    # restart rule: no boot pass lists an Attempt the durable worker settled.
    assert resumed.is_set() and resumes == [(owner, pair['turn']['conversationId'],
                                             pair['turn']['turnId'], pair['attempt']['attemptId'])]


_INTERRUPTED_CALLS = {
    # PROJECTION-MEMORY-R4 (2026-11-11 21:32): only a read was in flight.
    'read_only': ({'toolName': 'fetch_url', 'toolCallId': 'call-read', 'status': 'running',
                   'executionEffect': {'state': 'entered', 'recovery': 'read_only'}}, False),
    # FE-COORD-VIEW-1: still waiting for its dispatch intent; its handler never entered.
    'never_entered': ({'toolName': 'delegate_project_work', 'toolCallId': 'call-wait',
                       'status': 'running'}, False),
    'idempotent': ({'toolName': 'create_memory', 'toolCallId': 'call-same', 'status': 'running',
                    'executionEffect': {'state': 'entered', 'recovery': 'idempotent'}}, False),
    'answered': ({'toolName': 'run_command', 'toolCallId': 'call-done', 'status': 'done',
                  'toolContent': 'exit 0',
                  'executionEffect': {'state': 'returned', 'recovery': 'reconcile'}}, False),
    # Its intent committed before the handler ran and no result followed.
    'cut_off': ({'toolName': 'run_command', 'toolCallId': 'call-write', 'status': 'running',
                 'executionEffect': {'state': 'entered', 'recovery': 'reconcile'}}, True),
    # 2026-11-15: a git ls-remote a restart cut off only read; it resumes by itself.
    'read_only_command': ({'toolName': 'run_command', 'toolCallId': 'call-remote', 'status': 'running',
                           'toolArgs': '{"command": "git ls-remote origin"}',
                           'executionEffect': {'state': 'entered', 'recovery': 'reconcile'}}, False),
    # A test run inside the Worker's own worktree: the resumed Worker re-checks its state.
    'verifiable_command': ({'toolName': 'run_command', 'toolCallId': 'call-test', 'status': 'running',
                            'toolArgs': '{"command": "python3 -m pytest -q tests/a.py"}',
                            'executionEffect': {'state': 'entered', 'recovery': 'reconcile'}}, False),
    # The same Worker pushing: a remote write of unknown outcome waits for its Coordinator.
    'remote_write': ({'toolName': 'run_command', 'toolCallId': 'call-write', 'status': 'running',
                      'toolArgs': '{"command": "git push origin HEAD"}',
                      'executionEffect': {'state': 'entered', 'recovery': 'reconcile'}}, True),
}


def _in_worker_worktree(monkeypatch):
    from lib.conversation_sync import worker_recovery
    monkeypatch.setattr(worker_recovery, 'isolated_worktree', lambda attempt: '/worktrees/worker')


@pytest.mark.parametrize('shape', sorted(_INTERRUPTED_CALLS))
def test_a_dead_worker_needs_review_only_for_a_call_cut_off_mid_effect(
        claimed, process_witness, monkeypatch, shape):
    """2026-11-11 21:32: eight Workers whose execution host had died settled as
    'worker_effect_outcome_unknown, retryPolicy manual' and none was continued; one had
    only fetch_url in flight. Only a ``reconcile`` call whose committed intent has no
    result is an unknown side effect, named for review. Every other interruption
    settles like the graceful quiesce, resumable, and the serving process settles it
    as restart recovery, so its settlement drain runs dispatch recovery."""
    from lib import turn_lifecycle as turns
    from lib.conversation_sync.worker_execution import execute_claimed_attempt
    from lib.conversations.restart_resume import unknown_effects_to_review
    context, pair, factory, owner = claimed
    process, witness = process_witness
    enter(claimed, witness)
    _in_worker_worktree(monkeypatch)
    row, review = deepcopy(_INTERRUPTED_CALLS[shape])
    row.update(roundNum=2, llmRound=1, toolArgs=row.get('toolArgs', '{}'))
    if 'executionEffect' in row:
        row['executionEffect'].update(operationId=uuid.uuid4().hex, scope='attempt')
    # The Worker's earlier answered round, so its checkpoint has work to resume from.
    earlier = {'toolName': 'read_files', 'toolCallId': 'call-earlier', 'status': 'done',
               'toolContent': 'file text', 'roundNum': 1, 'llmRound': 0, 'toolArgs': '{}',
               'executionEffect': {'operationId': uuid.uuid4().hex, 'scope': 'attempt',
                                   'state': 'returned', 'recovery': 'read_only'}}
    carrier = {'id': context.claim.task_id, 'convId': pair['turn']['conversationId'],
               '_attemptId': pair['attempt']['attemptId'], '_turnId': pair['turn']['turnId'],
               '_userId': owner, '_conversationWorkerContext': context, 'config': {},
               'status': 'running', 'content': '', 'toolRounds': [earlier, row]}
    turns.record_task_event(carrier, {'type': 'delta', 'content': 'working'})
    process.kill()
    process.wait()
    monkeypatch.setattr('lib.conversation_sync.task_start.start_conversation_attempt_executor',
                        lambda *a, **kw: pytest.fail('interrupted effects were replayed'))
    drained = []
    monkeypatch.setattr(turns, '_drain_queue_after_settlement',
                        lambda task, *args, **kwargs: drained.append(task.get('_abort_reason')))

    execute_claimed_attempt(context, context.claim.payload)
    turn = turns.get_turn(pair['turn']['conversationId'], pair['turn']['turnId'], user_id=owner)
    settlement = turn['settlement']
    assert (turn['status'], settlement['cause']) == ('interrupted', 'server_restart')
    assert {'continue', 'checkpoint_resume'} & {option['operation'] for option in settlement['resumeOptions']}
    error = settlement.get('error')
    if review:
        assert (error['code'], error['retryPolicy']) == (
            'worker_effect_outcome_unknown', {'mode': 'manual', 'automatic': False})
        assert error['unknownEffects'] == [{'toolName': 'run_command', 'toolCallId': 'call-write',
                                            'operationId': row['executionEffect']['operationId']}]
        assert [(item['effectClass'], item['decision']) for item in error['cutCalls']] == [
            ('unknown', 'needs_decision')]
        assert 'run_command call-write' in error['message']
        assert unknown_effects_to_review(turn) == error['unknownEffects']
    else:
        assert error is None, error
        assert unknown_effects_to_review(turn) == []
    # The boot decision is recorded with the exit receipt, one entry per cut call.
    result = factory().query('task_results.replay_get', {
        'key': context.claim.task_id, 'user_id': owner, 'include_metadata': True})
    expected = {'read_only': 'read_only', 'idempotent': 'idempotent', 'read_only_command': 'read_only',
                'verifiable_command': 'verifiable', 'cut_off': 'unknown', 'remote_write': 'unknown'}
    assert [(item['toolCallId'], item['effectClass'], item['decision'])
            for item in result['metadata'].get('restartCutCalls') or ()] == (
        [(row['toolCallId'], expected[shape], 'needs_decision' if review else 'resume')]
        if shape in expected else [])
    assert drained == ['restart_recovery']


def test_a_paused_automatic_resume_is_named_in_the_settlement_and_keeps_continue(
        claimed, process_witness, monkeypatch):
    """2026-11-17: a generation whose automatic resume stood down (the restart-storm
    guard) settled the dead worker's Turn ``interrupted`` with no error, so the owner
    saw a Turn that neither continued nor said why. Its settlement names the pause
    and still offers Continue; restart resume leaves it to the owner."""
    from lib import turn_lifecycle as turns
    from lib.conversation_sync.worker_execution import execute_claimed_attempt
    from lib.conversations import restart_resume
    context, pair, factory, owner = claimed
    process, witness = process_witness
    enter(claimed, witness)
    carrier = {'id': context.claim.task_id, 'convId': pair['turn']['conversationId'],
               '_attemptId': pair['attempt']['attemptId'], '_turnId': pair['turn']['turnId'],
               '_userId': owner, '_conversationWorkerContext': context, 'config': {},
               'status': 'running', 'content': '', 'thinking': 'planning', 'toolRounds': []}
    turns.record_task_event(carrier, {'type': 'delta', 'thinking': 'planning'})
    process.kill()
    process.wait()
    monkeypatch.setattr('lib.conversation_sync.task_start.start_conversation_attempt_executor',
                        lambda *a, **kw: pytest.fail('a paused Turn was resumed automatically'))
    monkeypatch.setattr(restart_resume, '_PREVIOUS_SHUTDOWN',
                        {'verdict': 'unclean', 'restart_storm': True})
    resume_recovered_turn = restart_resume.resume_recovered_turn
    resumed, resumes = _watch_recovered_resume(monkeypatch)

    execute_claimed_attempt(context, context.claim.payload)
    turn = turns.get_turn(pair['turn']['conversationId'], pair['turn']['turnId'], user_id=owner)
    settlement = turn['settlement']
    assert (turn['status'], settlement['cause']) == ('interrupted', 'server_restart')
    assert 'continue' in {option['operation'] for option in settlement['resumeOptions']}
    error = settlement['error']
    assert error['code'] == 'automatic_resume_paused' and error['severity'] == 'warning'
    assert error['automaticResume']['state'] == 'paused'
    assert error['automaticResume']['guard'] == 'restart_storm'
    assert 'crash loop' in error['message']
    assert restart_resume.unknown_effects_to_review(turn) == []
    ids = (owner, pair['turn']['conversationId'], pair['turn']['turnId'],
           pair['attempt']['attemptId'])
    assert resumed.wait(30) and resumes == [ids]
    verdict = resume_recovered_turn(*ids)
    assert verdict['outcome'] == 'not_resumed' and 'crash loop' in verdict['reason']


@pytest.mark.parametrize('shape', sorted(set(_INTERRUPTED_CALLS) - {'answered'}))
def test_a_dead_worker_whose_first_call_was_cut_keeps_it_held(
        claimed, process_witness, monkeypatch, shape):
    """RESTART-DRILL-1 on GATE-R4's B7 carry 1ae2d8667c (2026-11-13): a Worker whose execution
    host died while its FIRST call ran settled offering Continue (B7), and the owner's
    Continue resumed from the Turn's input, where the model issued the call again: the
    writes of worker-a/c ran twice. A cut call is not 'produced nothing': whatever its
    effect class, the Turn keeps its held settlement, Regenerate alone (a reconcile call
    also named for review), and restart resume never continues it."""
    from lib import turn_lifecycle as turns
    from lib.conversation_sync.worker_execution import execute_claimed_attempt
    from lib.conversations import restart_resume
    context, pair, factory, owner = claimed
    process, witness = process_witness
    enter(claimed, witness)
    _in_worker_worktree(monkeypatch)
    row, review = deepcopy(_INTERRUPTED_CALLS[shape])
    row.update(roundNum=1, llmRound=0, toolArgs=row.get('toolArgs', '{}'))
    if 'executionEffect' in row:
        row['executionEffect'].update(operationId=uuid.uuid4().hex, scope='attempt')
    carrier = {'id': context.claim.task_id, 'convId': pair['turn']['conversationId'],
               '_attemptId': pair['attempt']['attemptId'], '_turnId': pair['turn']['turnId'],
               '_userId': owner, '_conversationWorkerContext': context, 'config': {},
               'status': 'running', 'content': '', 'toolRounds': [row]}
    turns.record_task_event(carrier, {'type': 'delta', 'content': 'working'})
    process.kill()
    process.wait()
    monkeypatch.setattr('lib.conversation_sync.task_start.start_conversation_attempt_executor',
                        lambda *a, **kw: pytest.fail('interrupted effects were replayed'))
    monkeypatch.setattr(restart_resume, '_PREVIOUS_SHUTDOWN', None)
    resume_recovered_turn = restart_resume.resume_recovered_turn
    resumed, resumes = _watch_recovered_resume(monkeypatch)

    execute_claimed_attempt(context, context.claim.payload)
    turn = turns.get_turn(pair['turn']['conversationId'], pair['turn']['turnId'], user_id=owner)
    settlement = turn['settlement']
    assert (turn['status'], settlement['cause']) == ('interrupted', 'server_restart')
    assert [option['operation'] for option in settlement['resumeOptions']] == ['regenerate']
    review_effects = restart_resume.unknown_effects_to_review(turn)
    assert bool(review_effects) is review
    # The settlement drain hands it to restart resume, which leaves it held.
    ids = (owner, pair['turn']['conversationId'], pair['turn']['turnId'],
           pair['attempt']['attemptId'])
    assert resumed.wait(30) and resumes == [ids]
    verdict = resume_recovered_turn(*ids)
    assert verdict['outcome'] == 'not_resumed'
    assert verdict['reason'] == (restart_resume.describe_unknown_effects(review_effects) if review
                                 else 'only regenerate is offered; regenerate would redo the work')
    turn = turns.get_turn(pair['turn']['conversationId'], pair['turn']['turnId'], user_id=owner)
    assert (turn['status'], turn['currentAttemptId']) == ('interrupted', pair['attempt']['attemptId'])


def test_foreign_process_evidence_cannot_discharge_execution(claimed, process_witness):
    from lib.conversation_sync.worker_execution import execute_claimed_attempt
    from lib.durable_worker import WorkerDomainSettlementUnknown
    process, witness = process_witness
    enter(claimed, {**witness, 'host': witness['host'] + '-foreign'})
    process.kill()
    process.wait()
    context = claimed[0]
    with pytest.raises(WorkerDomainSettlementUnknown):
        execute_claimed_attempt(context, context.claim.payload)


@pytest.mark.parametrize('cache_facts', [
    {'cache_prefix_hwm': 17},
    {'last_turn_cache_read': 0},
    {'cache_prefix_hwm': 17, 'last_turn_cache_read': 23},
])
def test_exit_recovery_does_not_republish_saved_cache_candidates(
        claimed, process_witness, cache_facts):
    from lib.conversation_sync.worker_execution import execute_claimed_attempt
    from lib.task_replay.task_result_checkpoint_contract import (
        TASK_RESULT_CACHE_SETTINGS_CONTRACT, TASK_RESULT_CHECKPOINT_GUARD_CONTRACT,
    )
    context, pair, factory, owner = claimed
    process, witness = process_witness
    enter(claimed, witness)
    metadata = {'attemptId': pair['attempt']['attemptId'], 'turnId': pair['turn']['turnId'],
                'usage': {'input_tokens': 31}, 'receiptOwnedByDomain': 'preserved'}
    factory(write=True).command('task_results.checkpoint', {
        'key': context.claim.task_id, 'expected_version': 0,
        'guard_contract': TASK_RESULT_CHECKPOINT_GUARD_CONTRACT, 'require_parent': True,
        'cache_settings_contract': TASK_RESULT_CACHE_SETTINGS_CONTRACT,
        'worker_claim': context.publication_claim(), 'value': {
            'task_id': context.claim.task_id, 'conv_id': pair['turn']['conversationId'],
            'user_id': owner, 'status': 'running', 'content': 'saved output',
            'metadata': json.dumps(metadata), **cache_facts}}, 'seed-cache-recovery')
    factory(write=True).command('conversation.settings.update', {
        'conv_id': pair['turn']['conversationId'], 'user_id': owner,
        'updates': {'cachePrefixHWM': 47, 'lastTurnCacheRead': 53}}, 'newer-cache-facts')
    process.kill()
    process.wait()
    outcome = execute_claimed_attempt(context, context.claim.payload)
    assert outcome.status == 'failed'
    assert execute_claimed_attempt(context, context.claim.payload) == outcome
    result = factory().query('task_results.replay_get', {
        'key': context.claim.task_id, 'user_id': owner, 'include_metadata': True,
        'include_terminal_payload': True})
    assert result['content'] == 'saved output'
    assert result['metadata']['usage'] == metadata['usage']
    assert result['metadata']['receiptOwnedByDomain'] == 'preserved'
    conversation = factory().query('conversation.get', {
        'conv_id': pair['turn']['conversationId'], 'user_id': owner, 'derive_messages': False})
    assert conversation['metadata']['settings']['cachePrefixHWM'] == 47
    assert conversation['metadata']['settings']['lastTurnCacheRead'] == 53


@pytest.mark.parametrize('invalid_confirmation', [False, True])
def test_terminal_output_is_not_proof_of_required_completion_consumers(
        claimed, process_witness, invalid_confirmation):
    from lib import turn_lifecycle as turns
    from lib.conversation_sync.worker_execution import execute_claimed_attempt
    context, pair, factory, owner = claimed
    process, witness = process_witness
    enter(claimed, witness)
    carrier = {'id': context.claim.task_id, 'convId': pair['turn']['conversationId'],
        '_attemptId': pair['attempt']['attemptId'], '_turnId': pair['turn']['turnId'],
        '_userId': owner, '_conversationWorkerContext': context,
        'config': {}, 'status': 'done', 'finishReason': 'stop', 'content': 'final output'}
    turns.record_task_event(carrier, {'type': 'done', 'finishReason': 'stop'})
    metadata = {'attemptId': pair['attempt']['attemptId'], 'turnId': pair['turn']['turnId'],
                'usageComplete': True, 'usage': {'input_tokens': 17}}
    if invalid_confirmation:
        import hashlib
        from lib.storage.generated_worker_job_contract import WORKER_EXECUTION_EXIT_KEY
        from lib.storage.worker_execution import execution_witness
        encoded = json.dumps(execution_witness(witness, context.publication_claim()),
                             sort_keys=True, ensure_ascii=False, separators=(',', ':')).encode()
        metadata[WORKER_EXECUTION_EXIT_KEY] = {
            'format': 'tofu.conversation-worker-exit/v1',
            'entryDigest': hashlib.sha256(encoded).hexdigest(),
            'proof': 'process_dead', 'settlement': 'confirmed'}
    factory(write=True).command('task_results.checkpoint', {
        'key': context.claim.task_id, 'expected_version': 0,
        'worker_claim': context.publication_claim(), 'value': {
            'task_id': context.claim.task_id, 'conv_id': pair['turn']['conversationId'],
            'user_id': owner, 'status': 'done', 'content': 'final output',
            'metadata': json.dumps(metadata)}}, 'seed-terminal-before-exit')
    process.kill()
    process.wait()
    outcome = execute_claimed_attempt(context, context.claim.payload)
    assert outcome.status == 'failed'
    assert outcome.error['code'] == 'worker_effect_outcome_unknown'
    result = factory().query('task_results.replay_get', {
        'key': context.claim.task_id, 'user_id': owner, 'include_metadata': True,
        'include_terminal_payload': True})
    assert result['content'] == 'final output'
    assert result['metadata']['usageComplete'] is True
    assert result['metadata']['usage'] == {'input_tokens': 17}


def test_recovery_after_terminal_commit_loss_preserves_original_metadata(
        claimed, process_witness, monkeypatch):
    from lib import turn_lifecycle as turns
    from lib.conversation_sync.worker_execution import execute_claimed_attempt
    from lib.storage.errors import StorageError
    context, pair, factory, owner = claimed
    process, witness = process_witness
    enter(claimed, witness)
    metadata = {'attemptId': pair['attempt']['attemptId'], 'turnId': pair['turn']['turnId'],
                'usage': {'input_tokens': 17}, 'receiptOwnedByDomain': 'retain-exactly'}
    factory(write=True).command('task_results.checkpoint', {
        'key': context.claim.task_id, 'expected_version': 0,
        'worker_claim': context.publication_claim(), 'value': {
            'task_id': context.claim.task_id, 'conv_id': pair['turn']['conversationId'],
            'user_id': owner, 'status': 'running', 'content': 'saved',
            'metadata': json.dumps(metadata)}}, 'seed-recovery-row')
    process.kill()
    process.wait()
    original = turns.record_task_event
    def lost_ack(*args, **kwargs):
        original(*args, **kwargs)
        raise StorageError('database_unavailable', 'terminal acknowledgement lost')
    with monkeypatch.context() as fault:
        fault.setattr(turns, 'record_task_event', lost_ack)
        with pytest.raises(StorageError):
            execute_claimed_attempt(context, context.claim.payload)
    assert execute_claimed_attempt(context, context.claim.payload).status == 'failed'
    result = factory().query('task_results.replay_get', {
        'key': context.claim.task_id, 'user_id': owner, 'include_metadata': True})
    assert result['metadata']['usage'] == {'input_tokens': 17}
    assert result['metadata']['receiptOwnedByDomain'] == 'retain-exactly'
    assert result['metadata']['usageComplete'] is False


def test_failure_port_confirms_unknown_domain_receipt_before_transport_completion(claimed, monkeypatch):
    import time
    from lib.conversation_sync.worker_execution import execute_claimed_attempt, settle_claimed_failure
    from lib.durable_worker import StorageWorkerJobStore
    context, _, factory, owner = claimed
    def failed_preparer(*args, **kwargs):
        raise RuntimeError('preparer returned no external receipt')
    monkeypatch.setattr('lib.conversation_sync.task_start.start_conversation_attempt_executor', failed_preparer)
    with pytest.raises(RuntimeError) as failure:
        execute_claimed_attempt(context, context.claim.payload)
    outcome = settle_claimed_failure(context, context.claim.payload, failure.value)
    assert outcome.status == 'failed'
    assert outcome.error['code'] == 'worker_effect_outcome_unknown'
    completion = StorageWorkerJobStore(client_factory=factory).complete(
        context.claim, outcome=outcome, now_ms=time.time_ns() // 1_000_000)
    assert completion['ok'] is True
    result = factory().query('task_results.replay_get', {
        'key': context.claim.task_id, 'user_id': owner, 'include_metadata': True})
    assert result['metadata']['usageComplete'] is False


def _claim(factory, worker_id, *, lease_ms, shutdown_event=None):
    from lib.durable_worker import WorkerExecutionContext, WorkerJobClaim
    from tests.support.worker_job_time import wall_ms
    document = factory(write=True).command('worker_job.claim_next', {
        'worker_id': worker_id, 'task_kinds': ['conversation-attempt'],
        'now_ms': wall_ms(), 'lease_ms': lease_ms}, uuid.uuid4().hex)
    return WorkerExecutionContext(WorkerJobClaim.from_document(
        document, expected_worker_id=worker_id), shutdown_event=shutdown_event)


def _short_lease_claim(claimed, *, shutdown_event=None):
    """Re-claim the unentered fixture job at the authority's shortest lease.

    Heartbeats never shorten an accepted deadline, so the claim that executes
    must already hold the shortest lease for a test to outlive it.
    """
    from lib.durable_worker import StorageWorkerJobStore, WorkerJobSuspension
    from tests.support.worker_job_time import wall_ms
    context, _pair, factory, _owner = claimed
    store = StorageWorkerJobStore(client_factory=factory)
    assert store.defer(context.claim, now_ms=wall_ms(),
        outcome=WorkerJobSuspension(available_at_ms=wall_ms()),
        observed_cancel_sequence=context.claim.cancel_sequence)['ok'] is True
    return store, _claim(factory, 'original', lease_ms=10_000, shutdown_event=shutdown_event)


def _forced_reclamation_keeps(task_id):
    """TTL/memory-pressure reclamation must keep unrecorded exit evidence."""
    from lib.tasks_pkg.manager.runtime import chat_task_runtime
    carrier = chat_task_runtime.get(task_id)
    chat_task_runtime.cleanup_stale(max_age=0)
    assert chat_task_runtime.get(task_id) is carrier
    return carrier


@contextmanager
def _renewing(store, context):
    """Renew the original claim while it executes, as the runner's monitor does.

    Its shortest lease may then end only at the explicit expiry wait, never
    because a loaded host made executor startup slow.
    """
    from tests.support.worker_job_time import wall_ms
    stop, failures = threading.Event(), []

    def renew():
        try:
            while not stop.wait(1.0):
                renewed = store.heartbeat(context.claim, now_ms=wall_ms(), lease_ms=10_000,
                                          replay_cursor=context.replay_cursor)
                assert renewed['ok'] is True, renewed
        except BaseException as error:
            failures.append(error)

    thread = threading.Thread(target=renew, name='test-claim-renewal', daemon=True)
    thread.start()
    try:
        yield
    finally:
        stop.set()
        thread.join()
    if failures:
        raise failures[0]


def _join_event_delivery(task_id):
    """Wait out the stopped claim's in-flight event publication, never re-running it.

    A publication locks its job row under the claim fence and ``claim_next``
    skips locked rows, so a takeover claimed while that commit runs finds no
    job. The runner's claim loop just claims on its next pass; a single test
    claim must first join the run. A failed run ends the wait too.
    """
    from lib.tasks_pkg.event_delivery import EventDeliveryError, coordinator
    from lib.tasks_pkg.manager.runtime import chat_task_runtime
    lane = chat_task_runtime.get(task_id).get('_eventDeliveryLane')
    if lane is None:
        return
    try:
        coordinator().flush(lane, timeout=None, recover=False)
    except EventDeliveryError:
        pass


def _superseded_carrier_retired(original):
    """The takeover fences the replaced claim and retires its carrier."""
    from lib.tasks_pkg.manager.runtime import chat_task_runtime
    assert original.authority_lost
    assert chat_task_runtime.get(original.claim.task_id) is None


def _take_over_after_expiry(store, factory, original):
    """The authority accepted one last renewal, then storage-owned time expired it."""
    from tests.support.worker_job_time import wall_ms, wait_until_ms
    renewed = store.heartbeat(original.claim, now_ms=wall_ms(), lease_ms=10_000,
                              replay_cursor=original.replay_cursor)
    assert renewed['ok'] is True
    wait_until_ms(renewed['job']['leaseDeadlineMs'] + 1)
    takeover = _claim(factory, 'takeover', lease_ms=300_000)
    assert takeover.claim.task_id == original.claim.task_id
    assert takeover.fencing_token > original.fencing_token
    return takeover


def _run_claimed(monkeypatch, run):
    from lib import turn_lifecycle as turns
    from lib.conversation_sync import task_start
    monkeypatch.setattr(task_start, '_throttled_cleanup_old_tasks', lambda: None)
    monkeypatch.setattr(turns, 'build_api_messages',
                        lambda *a, **kw: [{'role': 'user', 'content': 'accepted input'}])
    monkeypatch.setattr('lib.tasks_pkg.orchestrator.api.run_task', run)


def _recover(monkeypatch, takeover):
    from lib.conversation_sync.worker_execution import execute_claimed_attempt
    monkeypatch.setattr('lib.conversation_sync.task_start.start_conversation_attempt_executor',
                        lambda *a, **kw: pytest.fail('lease takeover replayed entered effects'))
    outcome = execute_claimed_attempt(takeover, takeover.claim.payload)
    assert (outcome.status, outcome.error['code']) == ('failed', 'worker_effect_outcome_unknown')
    assert execute_claimed_attempt(takeover, takeover.claim.payload) == outcome
    return outcome


def _exit_metadata(factory, context, owner):
    return factory().query('task_results.replay_get', {
        'key': context.claim.task_id, 'user_id': owner, 'include_metadata': True})['metadata']


def _watch_recovered_resume(monkeypatch):
    """Record the settlement drain's resume of a recovered interruption."""
    from lib import message_queue
    from lib.conversations import restart_resume
    from lib.project_dispatch import recovery
    resumed, calls = threading.Event(), []
    monkeypatch.setattr(message_queue, 'get_queue_depth', lambda *a, **kw: 0)
    monkeypatch.setattr(message_queue, 'dispatch_completed_background_batch', lambda *a, **kw: None)
    monkeypatch.setattr(recovery, 'recover_conversation_dispatch', lambda *a, **kw: None)

    def resume_recovered_turn(owner, conversation_id, turn_id, attempt_id):
        calls.append((owner, conversation_id, turn_id, attempt_id))
        resumed.set()
        return {'outcome': 'resumed'}
    monkeypatch.setattr(restart_resume, 'resume_recovered_turn', resume_recovered_turn)
    return resumed, calls


@pytest.mark.parametrize('stop', ['lease_lost', 'shutdown'])
def test_takeover_names_the_lost_lease_of_a_joined_worker(claimed, monkeypatch, stop):
    """A lease storage fenced while its process lived is an interruption, not a failure.

    RESTART-DRILL-1 storage-replay (2026-11-12): the engine was killed and
    relaunched 90 s later while the execution host lived; every running Turn,
    reads and waits included, settled failed with 'worker lease ended before its
    result was saved' and nothing resumed it. A storage outage alone never settles
    a Turn failed: with no call cut off mid-effect it settles like the graceful
    quiesce, and this serving process's settlement drain resumes it. A stopping
    service fails the same checkpoint closed and leaves the resume to the next
    process. Nothing is replayed, and the joined carrier survives reclamation
    until recovery records its exit.
    """
    from lib import turn_lifecycle as turns
    from lib.agent_core.execution_session import settle_task_execution
    from lib.conversation_sync.worker_execution import execute_claimed_attempt
    from lib.durable_worker import WorkerJobSuspension, WorkerLeaseLost
    from lib.tasks_pkg.invocation import invocation_abort_requested
    from lib.tasks_pkg.manager import stamp_chat_task_terminal
    from tests.support.worker_job_time import wall_ms
    _unentered, pair, factory, owner = claimed
    shutdown = threading.Event() if stop == 'shutdown' else None
    store, context = _short_lease_claim(claimed, shutdown_event=shutdown)

    def run(task):
        # The heartbeat could not renew the lease (or the service is stopping);
        # the owner control port fails closed and the post-loop delivery-error
        # branch stops without writing.
        if shutdown is None:
            context.mark_authority_lost()
        else:
            shutdown.set()
        assert invocation_abort_requested(task)
        assert isinstance(task['_invocationDeliveryError'], WorkerLeaseLost)
        stamp_chat_task_terminal(task, status='error', finish_reason='error')
        settle_task_execution(task, event={'type': 'done', 'error': task.get('error'),
                                           'finishReason': 'error'})

    _run_claimed(monkeypatch, run)
    with _renewing(store, context):
        with pytest.raises(WorkerLeaseLost):
            execute_claimed_attempt(context, context.claim.payload)
    _forced_reclamation_keeps(context.claim.task_id)
    if shutdown is None:
        takeover = _take_over_after_expiry(store, factory, context)
    else:
        # The runner marks the stopped claim and releases its job for takeover.
        context.mark_authority_lost()
        _join_event_delivery(context.claim.task_id)
        assert store.defer(context.claim, now_ms=wall_ms(),
            outcome=WorkerJobSuspension(available_at_ms=wall_ms()),
            observed_cancel_sequence=context.claim.cancel_sequence)['ok'] is True
        takeover = _claim(factory, 'takeover', lease_ms=300_000)
    resumed, calls = _watch_recovered_resume(monkeypatch)
    from lib.conversation_sync import worker_recovery
    preserved = []
    monkeypatch.setattr(worker_recovery, '_preserve_live_working_view',
                        lambda task, turn: preserved.append((task.get('id'), turn.get('status'))))
    _recover(monkeypatch, takeover)
    _superseded_carrier_retired(context)
    settlement = turns.get_turn(pair['turn']['conversationId'], pair['turn']['turnId'],
                                user_id=owner)['settlement']
    assert (settlement['outcome'], settlement['cause'], settlement['evidence']) == (
        'interrupted', 'server_restart', 'system_recovery')
    # The live carrier's exact view is kept for the resume, once, after settlement.
    assert preserved == [(context.claim.task_id, 'interrupted')]
    assert settlement.get('error') is None, settlement.get('error')
    if shutdown is None:
        # This serving process resumes it now; no boot pass will ever list it.
        assert resumed.wait(30), 'the recovered interruption was never resumed'
        assert calls == [(owner, pair['turn']['conversationId'], pair['turn']['turnId'],
                          pair['attempt']['attemptId'])]
    else:
        assert calls == []
    metadata = _exit_metadata(factory, context, owner)
    assert metadata['usageComplete'] is False
    assert metadata['conversationWorkerExit']['settlement'] == 'unknown'
    assert metadata['conversationWorkerExit']['proof'] == 'joined'


@pytest.mark.parametrize('shape', [
    'no_calls', 'read_only', 'cut_off', 'malformed_with_cut_off', 'malformed_with_read_only',
    'missing_rounds', 'null_rounds', 'non_list_rounds', 'malformed_row',
    'malformed_effect', 'malformed_state', 'malformed_recovery', 'malformed_receipt',
])
def test_a_joined_failure_records_cut_call_safety_only_after_classification(
        claimed, monkeypatch, shape):
    from lib import turn_lifecycle as turns
    from lib.conversation_sync import worker_recovery
    from lib.conversation_sync.worker_execution import execute_claimed_attempt
    from lib.durable_worker import WorkerDomainSettlementUnknown
    context, pair, factory, owner = claimed
    call_shape = shape.removeprefix('malformed_with_')
    row, review = deepcopy(_INTERRUPTED_CALLS.get(call_shape, (None, False)))
    if row is not None:
        row.update(roundNum=1, llmRound=0, toolArgs='{}')
        row['executionEffect'].update(operationId=uuid.uuid4().hex, scope='attempt')

    # The executor joins without a terminal Turn or result. Inject the
    # exact recovery input below, independent of projection-writer timing.
    _run_claimed(monkeypatch, lambda task: None)
    monkeypatch.setattr(turns, '_drain_queue_after_settlement', lambda *a, **kw: None)
    with pytest.raises(WorkerDomainSettlementUnknown, match='terminal Turn'):
        execute_claimed_attempt(context, context.claim.payload)

    if shape != 'no_calls':
        # Fault-inject at the snapshot boundary: the normal projection writer
        # may discard malformed evidence before it can reach recovery.
        recover = worker_recovery.recover_exited_attempt

        def recover_with_unreadable_rounds(context, attempt, turn, *, task):
            projection = dict(turn['projection'])
            if shape == 'missing_rounds':
                del projection['toolRounds']
            else:
                call = deepcopy(_INTERRUPTED_CALLS['read_only'][0])
                effect = call['executionEffect']
                effect.update(operationId=uuid.uuid4().hex, scope='attempt')
                projection['toolRounds'] = {
                    'null_rounds': None,
                    'non_list_rounds': {'unexpected': 'object'},
                    'malformed_row': [None],
                    'malformed_effect': [{**call, 'executionEffect': 'entered'}],
                    'malformed_state': [{**call, 'executionEffect': {**effect, 'state': []}}],
                    'malformed_recovery': [{**call, 'executionEffect': {**effect, 'recovery': []}}],
                    'malformed_receipt': [{**call, 'toolModelContent': [None]}],
                    'read_only': [row],
                    'cut_off': [row],
                    'malformed_with_cut_off': [None, row],
                    'malformed_with_read_only': [None, row],
                }[shape]
            return recover(context, attempt, {**turn, 'projection': projection}, task=task)

        monkeypatch.setattr(worker_recovery, 'recover_exited_attempt', recover_with_unreadable_rounds)
    _recover(monkeypatch, context)

    turn = turns.get_turn(pair['turn']['conversationId'], pair['turn']['turnId'],
                          user_id=owner, include_projection=False)
    assert turn['status'] == 'failed'
    error = turn['settlement']['error']
    assert (error['code'], error['retryPolicy']) == (
        'worker_effect_outcome_unknown', {'mode': 'manual', 'automatic': False})
    if review:
        assert 'cutCallsClassifiedSafe' not in error
        assert error['unknownEffects'] == [{'toolName': row['toolName'],
            'toolCallId': row['toolCallId'], 'operationId': row['executionEffect']['operationId']}]
    else:
        if shape in ('no_calls', 'read_only'):
            assert error['cutCallsClassifiedSafe'] is True
        else:
            assert 'cutCallsClassifiedSafe' not in error
        assert not error.get('unknownEffects')
    metadata = _exit_metadata(factory, context, owner)
    assert metadata['usageComplete'] is False
    assert metadata['conversationWorkerExit']['settlement'] == 'unknown'


def test_takeover_settles_the_result_a_lost_lease_left_unsaved(claimed, monkeypatch):
    """Debt retained under a replaced claim can never commit, so it cannot gate recovery.

    The worker finished, but its lease was lost before the terminal write. That
    debt used to fail every re-claim until a restart killed the carrier. Its final
    answer never reached storage, so the Turn is interrupted, not failed: Continue
    redoes only the unsaved answer from the durable checkpoint.
    """
    from lib import turn_lifecycle as turns
    from lib.conversation_sync.worker_execution import execute_claimed_attempt
    from lib.durable_worker import WorkerLeaseLost
    from lib.tasks_pkg.manager import append_event, persist_task_result, stamp_chat_task_terminal
    _unentered, pair, factory, owner = claimed
    store, context = _short_lease_claim(claimed)

    def run(task):
        task['content'] = 'finished, never saved'
        stamp_chat_task_terminal(task, status='done', finish_reason='stop')
        context.mark_authority_lost()
        # The terminal event is withheld, not raised: the carrier keeps it as debt.
        append_event(task, {'type': 'done', 'finishReason': 'stop'})
        assert persist_task_result(task) is False

    _run_claimed(monkeypatch, run)
    with _renewing(store, context):
        with pytest.raises(WorkerLeaseLost):
            execute_claimed_attempt(context, context.claim.payload)
    carrier = _forced_reclamation_keeps(context.claim.task_id)
    assert carrier['_terminalPersistencePending'] is True
    takeover = _take_over_after_expiry(store, factory, context)
    _watch_recovered_resume(monkeypatch)
    _recover(monkeypatch, takeover)
    _superseded_carrier_retired(context)
    settlement = turns.get_turn(pair['turn']['conversationId'], pair['turn']['turnId'],
                                user_id=owner)['settlement']
    assert (settlement['outcome'], settlement['cause'], settlement['evidence']) == (
        'interrupted', 'server_restart', 'system_recovery')
    assert settlement.get('error') is None, settlement.get('error')
    # The receipt settled the attempt: the retired carrier neither owes nor
    # retries debt, and the replaced claim's undeliverable events are released.
    assert not carrier.get('_terminalPersistencePending')
    assert not carrier.get('_terminalPersistenceRetryReady')
    assert carrier.get('_eventDeliveryRevoked') is True
    metadata = _exit_metadata(factory, context, owner)
    assert metadata['usageComplete'] is False
    assert metadata['conversationWorkerExit']['settlement'] == 'unknown'


def test_replaced_claim_records_unknown_exit_for_unacknowledged_terminal_debt(claimed, monkeypatch):
    """A committed terminal Turn whose required persistence never acknowledged.

    Under its own claim recovery keeps waiting for that debt. A newer claim
    cannot inherit it, so it records an unknown exit rather than confirming
    completion or waiting for a restart; the committed Turn stays as it was.
    """
    from lib import turn_lifecycle as turns
    from lib.conversation_sync.worker_execution import execute_claimed_attempt
    from lib.durable_worker import WorkerDomainSettlementUnknown
    from lib.tasks_pkg.manager import append_event, stamp_chat_task_terminal
    _unentered, pair, factory, owner = claimed
    store, context = _short_lease_claim(claimed)

    def run(task):
        task['content'] = 'terminal Turn, result not acknowledged'
        stamp_chat_task_terminal(task, status='done', finish_reason='stop')
        append_event(task, {'type': 'done', 'finishReason': 'stop'})
        task['_terminalPersistencePending'] = True

    _run_claimed(monkeypatch, run)
    with _renewing(store, context):
        with pytest.raises(WorkerDomainSettlementUnknown, match='persistence'):
            execute_claimed_attempt(context, context.claim.payload)
    # Nothing local knows the claim will be replaced; only the takeover fences it.
    assert not context.authority_lost
    carrier = _forced_reclamation_keeps(context.claim.task_id)
    takeover = _take_over_after_expiry(store, factory, context)
    _recover(monkeypatch, takeover)
    _superseded_carrier_retired(context)
    turn = turns.get_turn(pair['turn']['conversationId'], pair['turn']['turnId'], user_id=owner)
    assert turn['status'] == 'completed'
    assert turn['projection']['content'] == 'terminal Turn, result not acknowledged'
    assert not carrier.get('_terminalPersistencePending')
    metadata = _exit_metadata(factory, context, owner)
    assert metadata['conversationWorkerExit']['settlement'] == 'unknown'
    assert metadata['conversationWorkerExit']['proof'] == 'joined'


class _RefusingExitReceipts:
    """Refuse every conversation exit receipt with the native engine's refusal."""

    def __init__(self, client, refusals):
        self._client, self._refusals = client, refusals

    def __getattr__(self, name):
        return getattr(self._client, name)

    def command(self, operation, payload, command_id=None, *args, **kwargs):
        from lib.storage.errors import StorageError
        if (operation == 'task_results.checkpoint'
                and str(command_id).startswith('conversation-worker-exit:')):
            self._refusals.append(command_id)
            raise StorageError('database_protocol_error', 'database_protocol_error')
        return self._client.command(operation, payload, command_id, *args, **kwargs)


def test_refused_receipt_settles_once_and_releases_the_superseded_carrier(claimed, monkeypatch):
    """A refusal settles the job through the failure port, which reuses this carrier.

    So the handler keeps the carrier as exit evidence; once the port settles
    the job, the superseded claim is fenced and nothing retains the carrier.
    """
    from lib import storage
    from lib.conversation_sync.worker_execution import execute_claimed_attempt, settle_claimed_failure
    from lib.conversation_sync.worker_recovery import WorkerExitReceiptRefused
    from lib.durable_worker import WorkerLeaseLost
    from lib.tasks_pkg.manager import append_event, persist_task_result, stamp_chat_task_terminal
    from lib.tasks_pkg.manager.runtime import chat_task_runtime
    _unentered, _pair, factory, _owner = claimed
    store, context = _short_lease_claim(claimed)

    def run(task):
        task['content'] = 'finished, never saved'
        stamp_chat_task_terminal(task, status='done', finish_reason='stop')
        context.mark_authority_lost()
        append_event(task, {'type': 'done', 'finishReason': 'stop'})
        assert persist_task_result(task) is False

    _run_claimed(monkeypatch, run)
    with _renewing(store, context):
        with pytest.raises(WorkerLeaseLost):
            execute_claimed_attempt(context, context.claim.payload)
    carrier = _forced_reclamation_keeps(context.claim.task_id)
    takeover = _take_over_after_expiry(store, factory, context)
    refusals = []
    monkeypatch.setattr(storage, 'get_storage_client',
                        lambda **kw: _RefusingExitReceipts(factory(**kw), refusals))
    with pytest.raises(WorkerExitReceiptRefused) as refusal:
        execute_claimed_attempt(takeover, takeover.claim.payload)
    assert refusals
    # Still the exit evidence the failure port needs: removing it here would
    # make that port refuse for want of physical-exit evidence on every claim.
    assert _forced_reclamation_keeps(context.claim.task_id) is carrier
    outcome = settle_claimed_failure(takeover, takeover.claim.payload, refusal.value)
    assert (outcome.status, outcome.error['code']) == ('failed', 'worker_exit_receipt_refused')
    assert context.authority_lost
    assert carrier.get('_eventDeliveryRevoked') is True
    assert not any(carrier.get(key) for key in (
        '_exitReceiptPending', '_terminalTurnPending', '_terminalPersistencePending'))
    chat_task_runtime.cleanup_stale(max_age=0)
    assert chat_task_runtime.get(context.claim.task_id) is None


@pytest.mark.parametrize('stopped', [False, True], ids=['failure', 'stop'])
def test_refused_exit_receipt_settles_its_job_once_instead_of_being_reclaimed(
        claimed, process_witness, monkeypatch, stopped):
    """An authority refusal repeats on every claim, so it is a settled verdict.

    Reported as an unknown settlement, it left the lease to lapse and the job
    was re-claimed every lease forever. The terminal job keeps the refusal as
    its durable reason; the Turn is already terminal and nothing is replayed.
    """
    import time
    import uuid
    from lib import storage
    from lib import turn_lifecycle as turns
    from lib.conversation_sync.worker_execution import conversation_registration
    from lib.durable_worker import StorageWorkerJobStore, SynchronousWorkerRunner, WorkerJobSuspension
    from lib.storage.errors import StorageError
    context, pair, factory, owner = claimed
    process, witness = process_witness
    enter(claimed, witness)
    process.kill()
    process.wait()
    if stopped:
        accepted = factory(write=True).command('worker_job.request_cancel', {
            'task_id': context.claim.task_id, 'user_id': owner,
            'now_ms': time.time_ns() // 1_000_000, 'reason': 'user_stop'}, uuid.uuid4().hex)
        assert accepted['accepted'] is True
    store = StorageWorkerJobStore(client_factory=factory)
    now_ms = time.time_ns() // 1_000_000
    # Release the fixture's claim so an ordinary runner claims the job.
    assert store.defer(context.claim, now_ms=now_ms, outcome=WorkerJobSuspension(
        available_at_ms=now_ms, replay_cursor=context.replay_cursor),
        observed_cancel_sequence=0)['ok'] is True
    refusals = []

    class RefusingAuthority:
        def __init__(self, client):
            self._client = client

        def __getattr__(self, name):
            return getattr(self._client, name)

        def command(self, operation, payload, command_id=None, *args, **kwargs):
            if (operation == 'task_results.checkpoint'
                    and str(command_id).startswith('conversation-worker-exit:')):
                refusals.append(command_id)
                # The exact refusal the native engine sent for every receipt.
                raise StorageError('database_protocol_error', 'database_protocol_error')
            return self._client.command(operation, payload, command_id, *args, **kwargs)

    monkeypatch.setattr(storage, 'get_storage_client', lambda **kw: RefusingAuthority(factory(**kw)))
    # The dead worker's Turn produced nothing, so its restart interruption offers
    # Continue (B7) and the settlement drain hands it to restart resume, whose new
    # Attempt is another job: record that hand-off so this runner sees only the
    # refused job.
    resumed, resumes = _watch_recovered_resume(monkeypatch)
    runner = SynchronousWorkerRunner(worker_id='refused-receipt-runner', store=store,
                                     registrations=[conversation_registration()])
    expected = 'cancelled' if stopped else 'failed'
    assert runner.run_once().state == expected
    assert refusals
    job = factory().query('worker_job.get', {'task_id': context.claim.task_id, 'user_id': owner})
    assert job['status'] == expected
    assert job['error']['code'] == 'worker_exit_receipt_refused'
    assert job['error']['retryable'] is False
    assert 'database_protocol_error' in job['error']['detail']
    assert turns.get_attempt(pair['attempt']['attemptId'], user_id=owner)['status'] in (
        'failed', 'interrupted')
    assert runner.run_once().state == 'idle'
    if stopped:
        assert resumes == []
    else:
        assert resumed.wait(30) and resumes == [(owner, pair['turn']['conversationId'],
                                                 pair['turn']['turnId'], pair['attempt']['attemptId'])]


REMOVED = {'code': 'worker_attempt_removed', 'retryable': False}


def _delete_output_turn(pair, owner):
    from lib import turn_lifecycle as turns
    deleted = turns.delete_turns(pair['turn']['conversationId'], [pair['turn']['turnId']],
                                 user_id=owner)
    assert pair['turn']['turnId'] in deleted['deletedTurnIds']


@pytest.mark.parametrize('stopped', [False, True], ids=['failure', 'stop'])
def test_job_of_a_deleted_turn_settles_once_instead_of_being_reclaimed(claimed, monkeypatch, stopped):
    """Live 2026-11-11: the owner deleted a settled Turn while its job was still claimed.

    Every claim then read "Attempt not found" and reported an unknown
    settlement, so the job was re-claimed about 13,800 times in 13 hours.
    Deletion removes the Attempt with its Turn and nothing revives executable
    work, so the absence is a verdict: the job settles once, nothing runs.
    """
    import time
    import uuid
    from lib import turn_lifecycle as turns
    from lib.conversation_sync.worker_execution import conversation_registration
    from lib.durable_worker import StorageWorkerJobStore, SynchronousWorkerRunner, WorkerJobSuspension
    context, pair, factory, owner = claimed
    enter(claimed, None)
    carrier = {'id': context.claim.task_id, 'convId': pair['turn']['conversationId'],
        '_attemptId': pair['attempt']['attemptId'], '_turnId': pair['turn']['turnId'],
        '_userId': owner, '_conversationWorkerContext': context, 'config': {},
        'status': 'aborted', 'aborted': True, 'finishReason': 'aborted'}
    turns.record_task_event(carrier, {'type': 'aborted'})
    assert turns.get_attempt(pair['attempt']['attemptId'], user_id=owner)['status'] == 'interrupted'
    if stopped:
        accepted = factory(write=True).command('worker_job.request_cancel', {
            'task_id': context.claim.task_id, 'user_id': owner,
            'now_ms': time.time_ns() // 1_000_000, 'reason': 'user_stop'}, uuid.uuid4().hex)
        assert accepted['accepted'] is True
    _delete_output_turn(pair, owner)
    store = StorageWorkerJobStore(client_factory=factory)
    now_ms = time.time_ns() // 1_000_000
    # Release the fixture's claim so an ordinary runner claims the job.
    assert store.defer(context.claim, now_ms=now_ms, outcome=WorkerJobSuspension(
        available_at_ms=now_ms, replay_cursor=context.replay_cursor),
        observed_cancel_sequence=0)['ok'] is True
    monkeypatch.setattr('lib.conversation_sync.task_start.start_conversation_attempt_executor',
                        lambda *a, **kw: pytest.fail('a deleted Turn was executed'))
    runner = SynchronousWorkerRunner(worker_id='deleted-turn-runner', store=store,
                                     registrations=[conversation_registration()])
    expected = 'cancelled' if stopped else 'failed'
    assert runner.run_once().state == expected
    job = factory().query('worker_job.get', {'task_id': context.claim.task_id, 'user_id': owner})
    assert (job['status'], job['error']) == (expected, REMOVED)
    assert runner.run_once().state == 'idle'


def test_turn_deleted_before_its_claim_reads_the_receipt_settles_and_frees_the_carrier(
        claimed, monkeypatch):
    """The production race: the executor joined and its Turn settled, then the
    owner deleted the Turn before the claim read the settled Attempt."""
    from lib.conversation_sync import task_start
    from lib.conversation_sync.worker_execution import execute_claimed_attempt
    from lib.tasks_pkg.manager import append_event, persist_task_result, stamp_chat_task_terminal
    from lib.tasks_pkg.manager.runtime import chat_task_runtime
    context, pair, _factory, owner = claimed

    def run(task):
        task['content'] = 'answered before its Turn was deleted'
        append_event(task, {'type': 'delta', 'content': task['content']})
        stamp_chat_task_terminal(task, status='done', finish_reason='stop')
        append_event(task, {'type': 'done', 'finishReason': 'stop'})
        assert persist_task_result(task)

    _run_claimed(monkeypatch, run)
    start = task_start.start_conversation_attempt_executor

    def start_then_owner_deletes(*args, **kwargs):
        started = start(*args, **kwargs)
        _delete_output_turn(pair, owner)
        return started

    monkeypatch.setattr(task_start, 'start_conversation_attempt_executor', start_then_owner_deletes)
    outcome = execute_claimed_attempt(context, context.claim.payload)
    assert (outcome.status, outcome.error) == ('failed', REMOVED)
    # A later claim reaches the same verdict without starting anything.
    monkeypatch.setattr(task_start, 'start_conversation_attempt_executor',
                        lambda *a, **kw: pytest.fail('a deleted Turn was executed again'))
    assert execute_claimed_attempt(context, context.claim.payload) == outcome
    chat_task_runtime.cleanup_stale(max_age=0)
    assert chat_task_runtime.get(context.claim.task_id) is None


def test_a_missing_attempt_beside_its_turn_is_not_a_removal_verdict(claimed, monkeypatch):
    """A missing target alone never proves deletion; the settlement stays unconfirmed."""
    from lib import turn_lifecycle as turns
    from lib.conversation_sync.worker_execution import cancel_claimed_attempt, settle_claimed_failure
    from lib.durable_worker import StorageWorkerJobStore
    context, pair, factory, owner = claimed
    turns.abort_attempt(pair['attempt']['attemptId'], user_id=owner, withdraw_dispatch=False)
    context.observe_claim_state(StorageWorkerJobStore(client_factory=factory).claim_state(
        context.claim, now_ms=1))

    def absent(*_args, **_kwargs):
        raise turns.LifecycleNotFound('Attempt not found')

    monkeypatch.setattr(turns, 'get_attempt', absent)
    with pytest.raises(turns.LifecycleNotFound):
        settle_claimed_failure(context, context.claim.payload, RuntimeError('handler failed'))
    with pytest.raises(turns.LifecycleNotFound):
        cancel_claimed_attempt(context, context.claim.payload)
    assert turns.get_turn(pair['turn']['conversationId'], pair['turn']['turnId'],
                          user_id=owner)['turnId'] == pair['turn']['turnId']


_FORWARDED_OWNER_WORDS = 'niutrans/tofu也一样处理啊，和rangehow/tofu同步就好。'


def _steer_forward_into_orphaned_turn(claimed):
    """Incident 2026-11-16: a Global Router forward steered into a Turn whose executor was gone.

    The lead's Attempt still read ``running`` (its host had stopped), so
    ``route_to_project`` answered ``steered`` and committed a pending user-steer
    record that no executor would ever take.
    """
    from lib import turn_lifecycle as turns
    from lib.router.forwarding import forwarded_message
    from lib.turn_initiation import steer_author
    context, pair, _factory, owner = claimed
    enter(claimed, None)
    forwarded = {'conversationId': 'coordinator-global-router', 'turnId': 'router-turn',
                 'steerId': 'channel-owner-steer'}
    message = forwarded_message(_FORWARDED_OWNER_WORDS, forwarded, note='Answers question hg_1',
                                trigger={}, router_id='coordinator-global-router')
    record = turns.commit_user_steer(
        pair['turn']['conversationId'], pair['attempt']['attemptId'], command_id='router-forward:incident',
        text=message['content'], user_id=owner, author=steer_author(message, actor='human'))
    task = {'id': context.claim.task_id, '_activeWorkerCount': 0, '_userId': owner,
            '_conversationWorkerContext': context}
    return record['blockId'], task


def _recover_failed(claimed, task):
    from lib import turn_lifecycle as turns
    from lib.conversation_sync.worker_recovery import recover_exited_attempt
    context, pair, _factory, owner = claimed
    attempt = turns.get_attempt(pair['attempt']['attemptId'], user_id=owner, include_execution_config=True)
    turn = turns.get_turn(pair['turn']['conversationId'], pair['turn']['turnId'], user_id=owner)
    recover_exited_attempt(context, attempt, turn, task=task)
    turn = turns.get_turn(pair['turn']['conversationId'], pair['turn']['turnId'], user_id=owner)
    assert turn['status'] == 'failed'
    return {record['blockId']: record for record in turn['projection']['_userSteerInjects']}


def test_a_turn_recovery_fails_requeues_the_forward_its_executor_never_took(claimed, monkeypatch):
    """Recovery settles the Turn failed; the forward it never took becomes the lead's next Turn."""
    from lib.scheduler.conversation_dispatch import ScheduledTurnDispatch
    block_id, task = _steer_forward_into_orphaned_turn(claimed)
    _context, pair, _factory, owner = claimed
    sent = []

    def dispatch(conversation_id, message, tools, **kwargs):
        sent.append((conversation_id, message, kwargs))
        return ScheduledTurnDispatch('queued', queue_id='next-turn')

    monkeypatch.setattr('lib.scheduler.conversation_dispatch.dispatch_scheduled_turn', dispatch)
    records = _recover_failed(claimed, task)
    assert records[block_id]['deliveryState'] == 'queued'
    assert records[block_id]['queueId'] == 'next-turn'
    [(conversation_id, message, kwargs)] = sent
    assert conversation_id == pair['turn']['conversationId']
    # The owner's words keep their forwarded origin, so the next Turn verifies them again.
    assert message['content'] == _FORWARDED_OWNER_WORDS
    assert message['origin']['forwardedFrom']['steerId'] == 'channel-owner-steer'
    assert (kwargs['command_id'], kwargs['inject_mode'], kwargs['user_id']) == (
        'steer-requeue:' + block_id, 'queue', owner)


def test_a_forward_the_lead_cannot_take_is_bounced_to_the_global_router(claimed, monkeypatch):
    """A requeue the lead refuses is never silently pending: its sender learns why."""
    from lib.scheduler.conversation_dispatch import ScheduledTurnDispatch
    block_id, task = _steer_forward_into_orphaned_turn(claimed)
    _context, pair, _factory, owner = claimed
    sent = []

    def dispatch(conversation_id, message, tools, **kwargs):
        sent.append((conversation_id, message, kwargs))
        return ScheduledTurnDispatch('busy' if conversation_id == pair['turn']['conversationId']
                                     else 'started', 'router-task')

    monkeypatch.setattr('lib.scheduler.conversation_dispatch.dispatch_scheduled_turn', dispatch)
    records = _recover_failed(claimed, task)
    assert records[block_id]['deliveryState'] == 'pending'
    assert [conversation_id for conversation_id, _message, _kwargs in sent] == [
        pair['turn']['conversationId'], 'coordinator-global-router']
    _router, notice, kwargs = sent[1]
    assert notice['origin']['initiator'] == 'peer'
    assert 'forwardedFrom' not in notice['origin']
    assert 'busy' in notice['content'] and _FORWARDED_OWNER_WORDS in notice['content']
    assert pair['turn']['conversationId'] in notice['content']
    assert kwargs['inject_mode'] == 'steer' and kwargs['user_id'] == owner
    assert kwargs['command_id'].startswith('router-forward-undelivered:')

def test_a_released_entry_claim_settles_from_durable_evidence_in_another_process(
        claimed, process_witness, monkeypatch):
    """A surrendered entry claim is durable proof that its invocation ended.

    Incident 2026-11-28 01:25: a transient storage timeout failed the
    preparation settlement once. The runner released the entered Attempt's
    process-bound claim after its handler and heartbeat joined, and every later
    claim in another process refused with "Entered conversation requires
    physical-exit recovery evidence" while the idle entry process stayed alive.
    The claim token the Attempt entered under is immutable in its witness; a
    newer claim proves that holder surrendered it (a process-bound claim is
    never replaced while its holder is proved alive). Recovery settles from
    the Turn and the exit receipt, never from a process-local carrier.
    """
    import time
    from lib import turn_lifecycle as turns
    from lib.conversation_sync.worker_execution import (
        execute_claimed_attempt, settle_claimed_failure,
    )
    from lib.durable_worker import (
        StorageWorkerJobStore, WorkerExecutionContext, WorkerJobClaim,
        WorkerJobSuspension,
    )
    from lib.storage.generated_worker_job_contract import WORKER_EXECUTION_EXIT_KEY
    context, pair, factory, owner = claimed
    process, witness = process_witness
    enter(claimed, witness)  # the entry process stays alive for the whole test
    # The terminal settlement drains into the ordinary automatic resume of a
    # recovered interruption. This test owns the settlement, not that successor.
    resumed, resumes = _watch_recovered_resume(monkeypatch)

    store = StorageWorkerJobStore(client_factory=factory)
    now_ms = time.time_ns() // 1_000_000
    assert store.defer(context.claim, now_ms=now_ms, outcome=WorkerJobSuspension(
        available_at_ms=now_ms, replay_cursor=context.replay_cursor),
        observed_cancel_sequence=0)['ok'] is True
    # The entry invocation has ended; an unrelated process takes the job next.
    document = factory(write=True).command('worker_job.claim_next', {
        'worker_id': 'released-entry-second-claim',
        'task_kinds': ['conversation-attempt'],
        'now_ms': now_ms + 1, 'lease_ms': 300_000}, uuid.uuid4().hex)
    second = WorkerExecutionContext(WorkerJobClaim.from_document(
        document, expected_worker_id='released-entry-second-claim'))
    assert second.claim.task_id == context.claim.task_id
    assert second.claim.fencing_token > context.claim.fencing_token
    assert process.poll() is None

    outcome = settle_claimed_failure(second, second.claim.payload, RuntimeError('handler failed'))
    assert (outcome.status, outcome.error.get('code')) == (
        'failed', 'worker_effect_outcome_unknown')
    # The settlement drain hands the recovered interruption to the ordinary
    # automatic resume, which continues the Turn in place under a new Attempt.
    assert resumed.wait(30)
    assert resumes == [(owner, pair['turn']['conversationId'],
                        pair['turn']['turnId'], pair['attempt']['attemptId'])]
    attempt = turns.get_attempt(pair['attempt']['attemptId'], user_id=owner)
    assert attempt['status'] == 'interrupted'
    turn = turns.get_turn(pair['turn']['conversationId'], pair['turn']['turnId'], user_id=owner)
    assert turn['settlement'].get('cause') == 'server_restart', turn['settlement']
    result = factory().query('task_results.replay_get', {
        'key': context.claim.task_id, 'user_id': owner, 'include_metadata': True})
    receipt = result['metadata'][WORKER_EXECUTION_EXIT_KEY]
    assert (receipt['proof'], receipt['settlement']) == ('joined', 'unknown')
    # A later claim repeats the same settlement without running the Attempt.
    monkeypatch.setattr('lib.conversation_sync.task_start.start_conversation_attempt_executor',
                        lambda *a, **kw: pytest.fail('a released entry was executed again'))
    assert execute_claimed_attempt(second, second.claim.payload).status == 'failed'
    assert process.poll() is None
