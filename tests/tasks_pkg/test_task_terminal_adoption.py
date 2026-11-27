"""Terminal candidates are never live execution authority for a retired carrier."""
from concurrent.futures import ThreadPoolExecutor
from copy import deepcopy
from threading import Event

import pytest

from lib.agent_core import push, task_abort_signal
from lib.agent_core.task_runtime import TaskCompletion, TaskRuntime


pytestmark = pytest.mark.unit
OWNER = 771
OTHER_OWNER = 772
WAIT = 5  # deadlock detection only; Events determine every interleaving
RESULT = {'artifact': 'synthetic original'}


@pytest.fixture
def make_runtime(monkeypatch):
    monkeypatch.setattr(task_abort_signal, 'ensure_watcher', lambda: None)
    pushed = []

    def capture(channel, task_id, event, *, user_id):
        pushed.append((user_id, deepcopy(event)))

    monkeypatch.setattr(push, 'push_event', capture)
    return lambda persist=None: (TaskRuntime('terminal-adoption', push_channel='paper',
                                             terminal_persist=persist), pushed)


@pytest.mark.parametrize(('receipt', 'new_owner', 'stop_first', 'error', 'verdict'), [
    ('ack', OTHER_OWNER, False, None, 'done'),
    ('ack', OWNER, True, None, 'aborted'),
    ('ack', OTHER_OWNER, True, 'original failure', 'error'),
    ('refused', OTHER_OWNER, False, None, 'done'),
    ('timeout-before-write', OWNER, True, 'original failure', 'error'),
    ('timeout-after-write', OTHER_OWNER, False, None, 'done'),
], ids=['late-ack', 'late-stop-ack-same-owner', 'late-error-ack',
        'false-ack', 'timeout-no-write-same-owner', 'write-then-lost-ack'])
def test_superseded_terminal_candidate_is_not_readopted_as_live(
        make_runtime, receipt, new_owner, stop_first, error, verdict):
    entered, release = Event(), Event()
    snapshots, records, completions = [], {}, []
    ambiguous = TimeoutError('synthetic store acknowledgement unavailable')

    def persist(carrier, snapshot):
        assert carrier is old
        snapshots.append(deepcopy(snapshot))
        entered.set()
        assert release.wait(WAIT), 'registry operations blocked behind persistence'
        if receipt in {'ack', 'timeout-after-write'}:
            records[(carrier['_userId'], carrier['id'])] = deepcopy(snapshot)
        if receipt.startswith('timeout'):
            raise ambiguous
        if receipt == 'refused':
            return False
        return None  # successful side-effect port is allowed to return None

    runtime, pushed = make_runtime(persist)
    old = runtime.create(user_id=OWNER)
    tid = old['id']
    assert runtime.mark_running(tid)
    if stop_first:
        assert runtime.abort_owned(tid, user_id=OWNER, expected_task=old)

    def commit():
        completions.append('once')
        return TaskCompletion(RESULT, {'receipt': 'original receipt'})

    def replace():
        assert runtime.get_owned(tid, user_id=OWNER) is old
        assert not runtime.abort_owned(tid, user_id=OWNER, expected_task=old)
        assert not runtime.finish(tid, expected_task=old, error='competing finish')
        assert runtime.discard(tid) is None
        new = runtime.create(task_id=tid, user_id=new_owner)
        return new, runtime.adopt(old)

    with ThreadPoolExecutor(max_workers=2) as workers:
        finished = workers.submit(runtime.finish, tid, expected_task=old, error=error,
                                  commit_result=commit, terminal_event_fields={'receipt': 'original receipt'})
        try:
            assert entered.wait(WAIT), 'finish never reached the actual persistence port'
            replacement, adopted_over_other = workers.submit(replace).result(timeout=WAIT)
        finally:
            release.set()
        if receipt == 'ack':
            assert finished.result(timeout=WAIT) is False  # no registered completion
        elif receipt == 'refused':
            with pytest.raises(RuntimeError, match='not acknowledged'):
                finished.result(timeout=WAIT)
        else:
            with pytest.raises(TimeoutError) as caught:
                finished.result(timeout=WAIT)
            assert caught.value is ambiguous

    assert runtime.get_owned(tid, user_id=new_owner) is replacement
    assert not runtime.abort_owned(tid, user_id=OWNER, expected_task=old)
    assert not replacement['abort_event'].is_set()
    page = runtime.poll(tid, 0)
    assert page['status'] == 'pending' and page['events'] == [] and not pushed
    assert runtime.remove_owned(tid, user_id=new_owner)
    first, again = runtime.adopt(old), runtime.adopt(old)
    stopped = runtime.abort_owned(tid, user_id=OWNER, expected_task=old)
    finished_again = runtime.finish(tid, expected_task=old, commit_result=commit,
                                    error='synthetic later error')
    assert (adopted_over_other, first, again, runtime.get(tid) is old,
            stopped, finished_again) == (False, False, False, False, False, False)
    assert not old['_executionTerminalizing']  # the original call physically exited
    assert runtime.poll(tid, 0)['error'] == 'not_found'
    assert not pushed and old['events'] == []
    assert completions == (['once'] if verdict == 'done' else [])
    [candidate] = snapshots
    assert candidate['status'] == verdict
    if error:
        assert candidate['error']['detail'] == error
    if receipt in {'ack', 'timeout-after-write'}:
        assert records == {(OWNER, tid): candidate}
    else:
        assert records == {}
    if receipt == 'ack':
        assert old['status'] == verdict and old['result'] == candidate['result']
        assert old['error'] == candidate['error'] and old['finished_at'] == candidate['finished_at']
        assert '_terminalPersistenceCandidate' not in old and not old.get('_terminalPersistencePending')
    else:
        assert old['status'] == 'running' and old['finished_at'] is None and old['error'] is None
        assert old['_terminalPersistencePending']
        assert old['_terminalPersistenceCandidate'] == {
            'state': candidate, 'event_fields': {'receipt': 'original receipt'}}


def test_unregistered_carrier_with_an_inflight_claim_cannot_be_adopted(make_runtime):
    entered, release = Event(), Event()

    def persist(_carrier, _snapshot):
        entered.set()
        assert release.wait(WAIT)

    runtime, pushed = make_runtime(persist)
    old = runtime.create(user_id=OWNER)
    tid = old['id']

    def replace_and_remove():
        runtime.create(task_id=tid, user_id=OTHER_OWNER)
        assert runtime.remove_owned(tid, user_id=OTHER_OWNER)
        assert runtime.get(tid) is None
        return runtime.adopt(old)

    with ThreadPoolExecutor(max_workers=2) as workers:
        finishing = workers.submit(runtime.finish, tid, expected_task=old, result=RESULT)
        try:
            assert entered.wait(WAIT)
            adopted = workers.submit(replace_and_remove).result(timeout=WAIT)
        finally:
            release.set()
        committed_locally = finishing.result(timeout=WAIT)

    assert (adopted, committed_locally, runtime.get(tid), pushed) == (False, False, None, [])
    assert old['status'] == 'done' and old['result'] == RESULT
    assert runtime.adopt(old) is False


def test_superseded_claim_is_retired_even_before_a_candidate_exists(make_runtime):
    entered, release = Event(), Event()
    effects, attempts = [], []
    runtime, pushed = make_runtime(lambda _carrier, candidate: attempts.append(candidate))
    # Legitimately adopted legacy carriers do not have an ExecutionSession
    # holding the ID while the completion callback executes.
    tid = 'synthetic-adopted-legacy'
    old = {'id': tid, '_userId': OWNER}
    assert runtime.adopt(old)

    def commit():
        effects.append('once')
        entered.set()
        assert release.wait(WAIT), 'replacement blocked behind completion effect'
        return TaskCompletion(RESULT, {})

    def replace_and_remove():
        runtime.create(task_id=tid, user_id=OTHER_OWNER)
        assert runtime.remove_owned(tid, user_id=OTHER_OWNER)

    with ThreadPoolExecutor(max_workers=2) as workers:
        finishing = workers.submit(runtime.finish, tid, expected_task=old, commit_result=commit)
        try:
            assert entered.wait(WAIT)
            workers.submit(replace_and_remove).result(timeout=WAIT)
        finally:
            release.set()
        assert finishing.result(timeout=WAIT) is False

    assert '_terminalPersistenceCandidate' not in old and not old.get('_terminalPersistencePending')
    assert not old['_executionTerminalizing'] and runtime.adopt(old) is False
    assert not runtime.finish(tid, expected_task=old, commit_result=commit)
    assert effects == ['once'] and not attempts and not pushed
    assert runtime.poll(tid, 0)['error'] == 'not_found'


def test_live_adoption_remains_idempotent_and_can_stop_and_finish(make_runtime):
    snapshots = []
    runtime, pushed = make_runtime(lambda carrier, candidate: snapshots.append((carrier, candidate)))
    task = {'id': 'synthetic-live-carrier', '_userId': OWNER}
    tid = task['id']
    assert runtime.adopt(task)
    assert runtime.append_event(tid, {'type': 'progress'}, expected_task=task, user_id=OWNER) == 0
    assert runtime.adopt(task)
    assert runtime.get_owned(tid, user_id=OWNER) is task
    assert runtime.abort_owned(tid, expected_task=task, user_id=OWNER)
    assert task['abort_event'].is_set()
    assert runtime.finish(tid, expected_task=task)
    assert not runtime.finish(tid, expected_task=task) and not runtime.adopt(task)
    [(carrier, candidate)] = snapshots
    assert carrier is task and candidate['status'] == 'aborted'
    progress, terminal = runtime.poll(tid, 0)['events']
    assert progress['type'] == 'progress' and progress['seq'] == 0
    assert terminal['type'] == terminal['status'] == 'aborted' and terminal['seq'] == 1
    assert pushed == [(OWNER, progress), (OWNER, terminal)]


def test_registered_unknown_retries_only_the_frozen_candidate(make_runtime):
    snapshots, records, effects = [], [], []

    def persist(_carrier, candidate):
        snapshots.append(deepcopy(candidate))
        if not records:
            records.append(deepcopy(candidate))
            raise TimeoutError('stored, but acknowledgement was lost')
        assert candidate == records[0]  # fake exact read-back, not a new write

    runtime, pushed = make_runtime(persist)
    task = runtime.create(user_id=OWNER)
    tid = task['id']

    def commit():
        effects.append('once')
        return TaskCompletion(RESULT, {'receipt': 'original receipt'})

    with pytest.raises(TimeoutError, match='acknowledgement was lost'):
        runtime.finish(tid, commit_result=commit)
    assert task['status'] == 'pending' and not pushed
    assert runtime.get_owned(tid, user_id=OWNER) is task
    assert not runtime.adopt(task)  # admission is not acknowledgement
    assert runtime.abort_owned(tid, user_id=OWNER, expected_task=task)
    assert runtime.finish(tid, expected_task=task, error='later error', commit_result=commit)
    assert effects == ['once'] and snapshots == records * 2
    [terminal] = runtime.poll(tid, 0)['events']
    assert terminal['type'] == 'done' and terminal['result'] == RESULT
    assert terminal['receipt'] == 'original receipt' and pushed == [(OWNER, terminal)]


def test_poll_repairs_only_the_carrier_with_the_frozen_candidate(monkeypatch, make_runtime):
    attempts = []

    def persist(carrier, candidate):
        attempts.append((carrier['_userId'], deepcopy(candidate)))
        if len(attempts) == 1:
            raise TimeoutError('synthetic unavailable ACK')

    runtime, pushed = make_runtime(persist)
    old = runtime.create(user_id=OWNER)
    tid = old['id']
    finish = runtime.finish
    with pytest.raises(TimeoutError, match='unavailable ACK'):
        finish(tid, result=RESULT)
    entered, release = Event(), Event()

    def pause_repair(*args, **kwargs):
        entered.set()
        assert release.wait(WAIT), 'test failed to release poll repair'
        return finish(*args, **kwargs)

    monkeypatch.setattr(runtime, 'finish', pause_repair)
    with ThreadPoolExecutor(max_workers=1) as worker:
        polling = worker.submit(runtime.poll, tid, 0)
        try:
            assert entered.wait(WAIT), 'poll never attempted its terminal repair'
            replacement = runtime.create(task_id=tid, user_id=OTHER_OWNER)
        finally:
            release.set()
        polling.result(timeout=WAIT)

    assert runtime.get_owned(tid, user_id=OTHER_OWNER) is replacement
    page = runtime.poll(tid, 0)
    assert (page['status'], page['events'], len(attempts), pushed) == ('pending', [], 1, [])
    assert old['_terminalPersistencePending'] and not old['events']
