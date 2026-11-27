"""Terminal replay and push belong to the carrier that actually settled."""
from concurrent.futures import ThreadPoolExecutor
from copy import deepcopy
from threading import Event

import pytest

from lib.agent_core import push, task_abort_signal
from lib.agent_core.task_runtime import TaskRuntime


pytestmark = pytest.mark.unit
OWNER = 771
OTHER_OWNER = 772
RESULT = {'body': 'synthetic result'}


@pytest.fixture
def terminal_runtime(monkeypatch):
    monkeypatch.setattr(task_abort_signal, 'ensure_watcher', lambda: None)
    pushed = []

    def capture(channel, task_id, event, *, user_id):
        pushed.append((channel, task_id, user_id, deepcopy(event)))

    monkeypatch.setattr(push, 'push_event', capture)
    return TaskRuntime('terminal-test', push_channel='paper'), pushed


@pytest.mark.parametrize(('stop_first', 'error', 'status'), [
    (False, None, 'done'),
    (True, None, 'aborted'),
    (False, 'synthetic failure', 'error'),
    (True, 'synthetic failure after Stop', 'error'),
], ids=['success', 'stop', 'error', 'error-wins-over-stop'])
def test_registered_finish_keeps_terminal_contract(terminal_runtime, stop_first, error, status):
    runtime, pushed = terminal_runtime
    task = runtime.create(user_id=OWNER, meta={'requestId': 'synthetic-request'})
    task_id = task['id']
    assert runtime.append_event(task_id, {'type': 'progress'},
                                expected_task=task, user_id=OWNER) == 0
    if stop_first:
        assert runtime.abort_owned(task_id, user_id=OWNER, expected_task=task)
    assert runtime.finish(task_id, result=RESULT if error is None else None, error=error,
                          degraded=True, degraded_reason='synthetic quality',
                          terminal_event_fields={'receipt': 'synthetic receipt'})
    assert not runtime.finish(task_id, result='duplicate', expected_task=task)
    assert not runtime.abort_owned(task_id, user_id=OWNER, expected_task=task)

    page = runtime.poll(task_id, 0)
    progress, terminal = page['events']
    assert [progress['seq'], terminal['seq']] == [0, 1]
    assert page['status'] == terminal['type'] == terminal['status'] == status
    assert terminal['taskId'] == task_id
    assert terminal['requestId'] == 'synthetic-request'
    assert terminal['receipt'] == 'synthetic receipt'
    assert terminal['artifact_quality'] == {'degraded': True, 'reason': 'synthetic quality'}
    if status == 'done':
        assert terminal['result'] == RESULT and 'error' not in terminal
    elif status == 'error':
        assert terminal['error']['detail'] == error and 'result' not in terminal
    else:
        assert 'result' not in terminal and 'error' not in terminal
    assert pushed == [('paper', task_id, OWNER, event) for event in page['events']]


@pytest.mark.parametrize('replacement_owner', [OTHER_OWNER, OWNER], ids=['different-owner', 'same-owner'])
@pytest.mark.parametrize('boundary', ['before-append', 'at-replay-lock'])
def test_retired_finish_cannot_publish_to_a_replacement(
        monkeypatch, terminal_runtime, replacement_owner, boundary):
    runtime, pushed = terminal_runtime
    old = runtime.create(user_id=OWNER, meta={'requestId': 'synthetic-original'})
    task_id = old['id']
    assert runtime.append_event(task_id, {'type': 'progress'},
                                expected_task=old, user_id=OWNER) == 0
    original_events = deepcopy(old['events'])
    waiting, resume = Event(), Event()

    def pause():
        waiting.set()
        assert resume.wait(10), 'test did not release the terminal publisher'

    if boundary == 'before-append':
        append = runtime.append_event

        def at_append(task_id, event, **kwargs):
            if event.get('receipt') == 'old terminal':
                pause()  # after finish's status commit, before append resolves any carrier
            return append(task_id, event, **kwargs)

        monkeypatch.setattr(runtime, 'append_event', at_append)
    else:
        lock = old['events_lock']

        class PausedReplayLock:
            def __enter__(self):
                pause()  # append has already selected a carrier; it has not accepted the event
                return lock.__enter__()

            def __exit__(self, *args):
                return lock.__exit__(*args)

        monkeypatch.setitem(old, 'events_lock', PausedReplayLock())

    with ThreadPoolExecutor(max_workers=1) as worker:
        finishing = worker.submit(runtime.finish, task_id, result=RESULT, expected_task=old,
                                  terminal_event_fields={'receipt': 'old terminal'})
        try:
            assert waiting.wait(10), 'finish never reached the terminal publication boundary'
            assert runtime.get_owned(task_id, user_id=OWNER) is old
            assert old['status'] == 'done' and old['result'] == RESULT
            assert not runtime.finish(task_id, error='competing finish', expected_task=old)
            replacement = runtime.create(task_id=task_id, user_id=replacement_owner,
                                         meta={'requestId': 'synthetic-replacement'})
            assert replacement is not old
            assert runtime.get_owned(task_id, user_id=replacement_owner) is replacement
        finally:
            resume.set()
        assert finishing.result(timeout=10) is True  # the original status commit still happened

    replay = runtime.poll(task_id, 0)
    assert (replay['status'], replay['events'], old['events'], pushed) == (
        'pending', [], original_events, [('paper', task_id, OWNER, original_events[0])])
    assert not runtime.finish(task_id, error='retired callback', expected_task=old)
    assert runtime.append_event(task_id, {'type': 'progress'},
                                expected_task=old, user_id=OWNER) is None

    assert runtime.append_event(task_id, {'type': 'progress'}, expected_task=replacement,
                                user_id=replacement_owner) == 0
    assert runtime.finish(task_id, expected_task=replacement, result='replacement result')
    replacement_events = runtime.poll(task_id, 0)['events']
    assert [event['type'] for event in replacement_events] == ['progress', 'done']
    assert replacement_events[-1]['result'] == 'replacement result'
    assert replacement_events[-1]['requestId'] == 'synthetic-replacement'
    assert pushed[1:] == [('paper', task_id, replacement_owner, event)
                          for event in replacement_events]


def test_already_accepted_terminal_push_stays_with_original_owner(monkeypatch, terminal_runtime):
    runtime, pushed = terminal_runtime
    old = runtime.create(user_id=OWNER)
    task_id = old['id']
    capture = push.push_event
    waiting, resume = Event(), Event()

    def hold_push(channel, task_id, event, *, user_id):
        if event.get('result') == RESULT:
            waiting.set()
            assert resume.wait(10), 'test did not release the accepted terminal push'
        capture(channel, task_id, event, user_id=user_id)

    monkeypatch.setattr(push, 'push_event', hold_push)
    with ThreadPoolExecutor(max_workers=1) as worker:
        finishing = worker.submit(runtime.finish, task_id, result=RESULT)
        try:
            assert waiting.wait(10), 'finish never reached push'
            [accepted] = runtime.poll(task_id, 0)['events']
            assert accepted['type'] == 'done' and accepted['result'] == RESULT and accepted['seq'] == 0
            replacement = runtime.create(task_id=task_id, user_id=OTHER_OWNER)
            assert runtime.get_owned(task_id, user_id=OTHER_OWNER) is replacement
        finally:
            resume.set()
        assert finishing.result(timeout=10) is True

    assert pushed == [('paper', task_id, OWNER, accepted)]
    replay = runtime.poll(task_id, 0)
    assert replay['status'] == 'pending' and replay['events'] == []
    assert runtime.finish(task_id, result='new result')
    assert runtime.poll(task_id, 0)['events'] == [pushed[-1][3]]
    assert pushed[-1][2] == OTHER_OWNER and pushed[-1][3]['result'] == 'new result'


def test_append_failure_preserves_acknowledged_verdict_and_releases_claim(monkeypatch, terminal_runtime):
    runtime, pushed = terminal_runtime
    task = runtime.create(user_id=OWNER)
    task_id = task['id']
    acknowledgments = []
    error = OSError('synthetic replay write failure')

    def persist(carrier, candidate):
        assert carrier is task and candidate['status'] == 'done'
        assert runtime.poll(task_id, 0)['status'] == 'pending' and not pushed
        acknowledgments.append(candidate)

    def fail_append(_task_id, _event, **_kwargs):
        assert len(acknowledgments) == 1
        raise error

    runtime.terminal_persist = persist
    monkeypatch.setattr(runtime, 'append_event', fail_append)
    with pytest.raises(OSError) as caught:
        runtime.finish(task_id, result=RESULT)
    assert caught.value is error
    page = runtime.poll(task_id, 0)
    assert page['status'] == 'done' and page['result'] == RESULT
    assert not page['events'] and not pushed
    assert not runtime.finish(task_id, error='duplicate') and len(acknowledgments) == 1
    assert runtime.remove_owned(task_id, user_id=OWNER)
