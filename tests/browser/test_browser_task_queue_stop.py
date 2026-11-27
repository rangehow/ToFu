"""Task Stop crosses the real browser dispatch and owner queue (no browser/network)."""
from concurrent.futures import ThreadPoolExecutor, TimeoutError
import json
import threading
from types import SimpleNamespace

import pytest

from lib.browser import dispatch
from lib.browser.protocol import ALL_CAPABILITIES
from lib.browser.queue import _dispatch, _owner, _registry, _state
from lib.tasks_pkg.handlers.browser import _handle_browser_tool
from lib.tasks_pkg.manager.cancellation import cancel_task
from lib.tasks_pkg.manager.runtime import chat_task_runtime
from lib.tasks_pkg.tool_dispatch.api import execute_tool_pipeline
from lib.tasks_pkg.tool_display import _build_tool_round_entry
from tests.tasks_pkg.test_tool_outcome_finality import observations, task_for  # noqa: F401

pytestmark = pytest.mark.unit
OWNER = 701
DEVICE = 'synthetic-device-a'


@pytest.fixture
def harness(monkeypatch):
    # Isolate the actual owner queue and device registry; do not replace policy,
    # dispatch, the Stop owner, or queue claim/settlement with fake logic.
    commands, clients = {}, {}
    for module in (_state, _dispatch, _registry):
        monkeypatch.setattr(module, '_commands', commands)
    for module in (_state, _registry):
        monkeypatch.setattr(module, '_clients', clients)
    monkeypatch.setattr(_owner, '_relay', lambda: None)
    monkeypatch.setattr(dispatch, '_STICKY_CLIENTS', dispatch.OrderedDict())
    import lib.tasks_pkg.coordinator_policy as coordinator
    import lib.tool_results.credential_redaction as redaction
    monkeypatch.setattr(coordinator, 'conversation_project_path', lambda *_a, **_k: None)
    monkeypatch.setattr(redaction, 'known_credential_redactor',
                        lambda **_kw: redaction.KnownCredentialRedactor.build([]))
    task_ids = []
    def make_task(owner=OWNER, name='browser_list_tabs'):
        task = chat_task_runtime.create(user_id=owner)
        task_ids.append(task['id'])
        assert chat_task_runtime.mark_running(task['id'])
        sample = task_for(_handle_browser_tool, name=name)
        task.update({key: sample[key] for key in ('_tool_env', '_toolContractDocumentsByName', 'config', 'model')})
        task.update({'aborted': False, 'convId': '', '_attended': False, 'toolRounds': []})
        return task
    yield commands, make_task
    for task_id in task_ids:
        chat_task_runtime.discard(task_id)


def register(device=DEVICE, owner=OWNER):
    _registry.mark_poll(device, owner_user_id=str(owner), protocol_version=2,
                        capabilities=sorted(ALL_CAPABILITIES))


def start_pipeline(task, device=DEVICE):
    name, arguments, call_id = 'browser_list_tabs', {}, 'synthetic-call'
    _, row, _ = _build_tool_round_entry(name, arguments, call_id, '{}', 1, False)
    row['llmRound'] = 0
    task['toolRounds'].append(row)
    call = {'id': call_id, 'type': 'function', 'function': {
        'name': name, 'arguments': json.dumps(arguments)}}
    messages, results = [], []
    def invoke():
        execute_tool_pipeline(task, [(call, name, call_id, arguments, 1, row, None)],
            cfg={'autoApply': True, 'browserClientId': device}, project_path=None,
            project_enabled=False, tool_list=[], messages=messages,
            all_search_results_text=[], round_num=0, model='test-model',
            internal_result_sink=SimpleNamespace(capture=lambda _id, result: results.append(result)))
    return invoke, row, messages, results


@pytest.mark.parametrize('claimed', [False, True], ids=['queued', 'claimed'])
def test_stop_withdraws_exact_queued_command_and_ignores_late_receipt(
        harness, observations, monkeypatch, claimed):
    commands, make_task = harness
    register()
    task = make_task()
    waiting = threading.Event()
    observed_tokens = []
    original_wait = _dispatch._wait_for_result
    def observed_wait(event, timeout, cancel_event):
        observed_tokens.append(cancel_event)
        waiting.set()
        return original_wait(event, timeout, cancel_event)
    monkeypatch.setattr(_dispatch, '_wait_for_result', observed_wait)
    invoke, row, messages, results = start_pipeline(task)
    claims = []
    with ThreadPoolExecutor(max_workers=1) as pool:
        future = pool.submit(invoke)
        assert waiting.wait(5), 'the actual browser queue was not entered'
        with _state._commands_lock:
            assert len(commands) == 1
            command_id = next(iter(commands))
        if claimed:
            claims = _dispatch.get_pending_commands(client_id=DEVICE, owner_user_id=str(OWNER))
            assert len(claims) == 1
        assert cancel_task(task['id'], user_id=OWNER, source='test')['signalled']
        assert cancel_task(task['id'], user_id=OWNER, source='test')['alreadyCancelled']
        try:
            future.result(timeout=1.0)
            finished_after_stop = True
        except TimeoutError:
            finished_after_stop = False
        with _state._commands_lock:
            queued_after_stop = command_id in commands
        # On an old implementation, release its blocked worker so this failing
        # specification reports the real stray-claim/late-receipt evidence.
        if not claimed:
            claims = _dispatch.get_pending_commands(client_id=DEVICE, owner_user_id=str(OWNER))
        accepted = False
        if claims:
            accepted = _dispatch.resolve_command(command_id, client_id=DEVICE,
                owner_user_id=str(OWNER), result=[{'id': 1, 'title': 'late synthetic receipt'}])
        future.result(timeout=5)
    monkeypatch.setattr(chat_task_runtime, 'append_event', lambda *_a, **_k: None)
    assert chat_task_runtime.finish(task['id'])
    from lib.turn_verdict import derive_turn_verdict, task_terminal_evidence
    verdict = derive_turn_verdict(task_terminal_evidence(task))
    print(f'REPRO claimed_before_stop={claimed} token_identity={observed_tokens == [task["abort_event"]]} '
          f'queue_after_stop={queued_after_stop} extension_claims={len(claims)} '
          f'late_receipt_accepted={accepted} task_status={task["status"]} '
          f'turn_verdict={verdict.status} round_status={row.get("status")}')
    assert observed_tokens == [task['abort_event']]
    assert finished_after_stop and not queued_after_stop
    assert len(claims) == int(claimed)
    assert not accepted
    assert task['status'] == 'aborted'
    assert str(verdict.status) in ('interrupted', 'TurnStatus.INTERRUPTED')
    assert 'late synthetic receipt' not in json.dumps({'row': row, 'messages': messages}, default=str)
    # A reconnect/re-poll cannot resurrect the withdrawn occurrence.
    register()
    assert _dispatch.get_pending_commands(client_id=DEVICE, owner_user_id=str(OWNER)) == []


def test_stop_racing_claim_before_waiter_observes_cancellation(harness, observations, monkeypatch):
    commands, make_task = harness
    register()
    task = make_task()
    entered, release = threading.Event(), threading.Event()
    original_wait = _dispatch._wait_for_result
    def paused_wait(event, timeout, cancel_event):
        entered.set()
        assert release.wait(5)
        return original_wait(event, timeout, cancel_event)
    monkeypatch.setattr(_dispatch, '_wait_for_result', paused_wait)
    invoke, row, _, _ = start_pipeline(task)
    claims = []
    with ThreadPoolExecutor(max_workers=1) as pool:
        future = pool.submit(invoke)
        try:
            assert entered.wait(5)
            with _state._commands_lock:
                command_id = next(iter(commands))
            assert cancel_task(task['id'], user_id=OWNER, source='test')['signalled']
            # Force the worst ordering: Stop has been signalled but its waiting
            # thread has not yet observed it. A new claim must not act.
            claims = _dispatch.get_pending_commands(client_id=DEVICE, owner_user_id=str(OWNER))
            if claims:
                _dispatch.resolve_command(command_id, client_id=DEVICE,
                    owner_user_id=str(OWNER), result=[])
        finally:
            release.set()
        future.result(timeout=5)
    print(f'REPRO stop_before_claim_race extension_claims={len(claims)} round_status={row.get("status")}')
    assert claims == []


def test_pre_cancelled_task_never_issues_a_command(harness, observations):
    commands, make_task = harness
    register()
    task = make_task()
    assert cancel_task(task['id'], user_id=OWNER, source='test')['signalled']
    invoke, row, messages, _ = start_pipeline(task)
    invoke()
    assert commands == {}
    assert _dispatch.get_pending_commands(client_id=DEVICE, owner_user_id=str(OWNER)) == []
    assert row['status'] == 'aborted'
    assert 'Task aborted' in json.dumps(messages)


def test_stop_racing_late_receipt_before_waiter_observes_cancellation(
        harness, observations, monkeypatch):
    commands, make_task = harness
    register()
    task = make_task()
    entered, release = threading.Event(), threading.Event()
    original_wait = _dispatch._wait_for_result
    def paused_wait(event, timeout, cancel_event):
        entered.set()
        assert release.wait(5)
        return original_wait(event, timeout, cancel_event)
    monkeypatch.setattr(_dispatch, '_wait_for_result', paused_wait)
    invoke, row, messages, _ = start_pipeline(task)
    accepted = None
    with ThreadPoolExecutor(max_workers=1) as pool:
        future = pool.submit(invoke)
        try:
            assert entered.wait(5)
            claim = _dispatch.get_pending_commands(client_id=DEVICE, owner_user_id=str(OWNER))
            assert len(claim) == 1
            assert cancel_task(task['id'], user_id=OWNER, source='test')['signalled']
            accepted = _dispatch.resolve_command(claim[0]['id'], client_id=DEVICE,
                owner_user_id=str(OWNER), result=[{'id': 1, 'title': 'too-late'}])
        finally:
            release.set()
        future.result(timeout=5)
    print(f'REPRO stop_before_late_receipt_race accepted={accepted} round_status={row.get("status")}')
    assert accepted is False
    assert 'too-late' not in json.dumps({'row': row, 'messages': messages}, default=str)


@pytest.mark.parametrize('other_owner', [OWNER, OWNER + 1], ids=['same-owner', 'other-owner'])
def test_stop_does_not_cancel_an_independent_task(harness, observations, monkeypatch, other_owner):
    commands, make_task = harness
    other_device = 'synthetic-device-b'
    register()
    register(other_device, other_owner)
    first, other = make_task(), make_task(other_owner)
    both_waiting = threading.Event()
    entered = []
    lock = threading.Lock()
    original_wait = _dispatch._wait_for_result
    def observe(event, timeout, cancellation):
        with lock:
            entered.append(cancellation)
            if len(entered) == 2:
                both_waiting.set()
        return original_wait(event, timeout, cancellation)
    monkeypatch.setattr(_dispatch, '_wait_for_result', observe)
    call_a, row_a, _, _ = start_pipeline(first)
    call_b, row_b, messages_b, _ = start_pipeline(other, other_device)
    with ThreadPoolExecutor(max_workers=2) as pool:
        future_a, future_b = pool.submit(call_a), pool.submit(call_b)
        try:
            assert both_waiting.wait(5)
            # A foreign owner has no authority over A's Stop or its queue route.
            assert not cancel_task(first['id'], user_id=OWNER + 2, source='test')['found']
            assert _dispatch.get_pending_commands(client_id=DEVICE,
                                                   owner_user_id=str(OWNER + 2)) == []
            assert not first['abort_event'].is_set() and not other['abort_event'].is_set()
            assert cancel_task(first['id'], user_id=OWNER, source='test')['signalled']
            future_a.result(timeout=3)
            with _state._commands_lock:
                assert len(commands) == 1
                assert next(iter(commands.values()))['target_client'] == other_device
            claim = _dispatch.get_pending_commands(client_id=other_device,
                                                    owner_user_id=str(other_owner))
            assert len(claim) == 1
            assert not _dispatch.resolve_command(claim[0]['id'], client_id=other_device,
                                                  owner_user_id=str(OWNER + 2), result=[])
            assert _dispatch.resolve_command(claim[0]['id'], client_id=other_device,
                                              owner_user_id=str(other_owner), result=[])
            future_b.result(timeout=3)
            assert not other['abort_event'].is_set()
        finally:
            # Test teardown never abandons its fake commands if an assertion fails.
            for task, future in ((first, future_a), (other, future_b)):
                if not future.done():
                    cancel_task(task['id'], user_id=task['_userId'], source='test-cleanup')
    assert row_a['status'] == 'aborted'
    assert row_b['status'] == 'done'
    assert 'Open tabs (0 total)' in json.dumps(messages_b)
    assert commands == {}


def test_success_and_extension_failure_without_stop(harness, observations, monkeypatch):
    commands, make_task = harness
    register()
    entered = threading.Event()
    original_wait = _dispatch._wait_for_result
    def observe(event, timeout, cancellation):
        entered.set()
        return original_wait(event, timeout, cancellation)
    monkeypatch.setattr(_dispatch, '_wait_for_result', observe)
    for error in (None, 'synthetic extension failure'):
        entered.clear()
        task = make_task()
        invoke, row, messages, _ = start_pipeline(task)
        with ThreadPoolExecutor(max_workers=1) as pool:
            future = pool.submit(invoke)
            try:
                assert entered.wait(5)
                claim = _dispatch.get_pending_commands(client_id=DEVICE, owner_user_id=str(OWNER))
                assert len(claim) == 1
                assert _dispatch.resolve_command(claim[0]['id'], client_id=DEVICE,
                    owner_user_id=str(OWNER), result=[] if error is None else None, error=error)
                future.result(timeout=3)
            finally:
                if not future.done():
                    cancel_task(task['id'], user_id=OWNER, source='test-cleanup')
        assert row['status'] == ('done' if error is None else 'error')
        assert ('Open tabs (0 total)' if error is None else error) in json.dumps(messages)
        assert not task['abort_event'].is_set()
        assert commands == {}


def test_completed_receipt_before_stop_wins_and_duplicate_cannot_rewrite(
        harness, observations, monkeypatch):
    _, make_task = harness
    register()
    task = make_task()
    entered, release = threading.Event(), threading.Event()
    original_wait = _dispatch._wait_for_result
    def paused(event, timeout, cancellation):
        entered.set()
        assert release.wait(5)
        return original_wait(event, timeout, cancellation)
    monkeypatch.setattr(_dispatch, '_wait_for_result', paused)
    invoke, _, messages, _ = start_pipeline(task)
    with ThreadPoolExecutor(max_workers=1) as pool:
        future = pool.submit(invoke)
        try:
            assert entered.wait(5)
            claim = _dispatch.get_pending_commands(client_id=DEVICE, owner_user_id=str(OWNER))
            assert len(claim) == 1
            command_id = claim[0]['id']
            assert _dispatch.resolve_command(command_id, client_id=DEVICE,
                                              owner_user_id=str(OWNER), result=[])
            assert not _dispatch.resolve_command(command_id, client_id=DEVICE,
                owner_user_id=str(OWNER), result=[{'id': 2, 'title': 'duplicate'}])
            assert cancel_task(task['id'], user_id=OWNER, source='test')['signalled']
        finally:
            release.set()
        future.result(timeout=3)
    # A receipt completed before Stop is real evidence, not an undone action;
    # the cancelled Turn may retain it according to the collector's ordering.
    assert 'duplicate' not in json.dumps(messages)


def test_runtime_legacy_sender_and_exact_live_cancel_token():
    from lib.browser.tool_runtime import BrowserToolRuntime
    cancel = threading.Event()
    observed = []
    def old_sender(command, params, *, timeout, client_id, owner_user_id):
        observed.append((command, client_id, owner_user_id))
        return [], None
    assert BrowserToolRuntime(str(OWNER), DEVICE, sender=old_sender).send('list_tabs') == ([], None)
    def current_sender(command, params, *, timeout, client_id, owner_user_id, cancel_event):
        assert cancel_event is cancel
        return [], None
    assert BrowserToolRuntime(str(OWNER), DEVICE, sender=current_sender,
                              cancel_event=cancel).send('list_tabs') == ([], None)
    assert observed == [('list_tabs', DEVICE, str(OWNER))]


def test_existing_relay_facade_forwards_the_same_stop_to_its_owner_without_network(
        harness, observations, monkeypatch):
    from lib.browser.bridge_relay import _method_table
    commands, make_task = harness
    register()
    task = make_task()
    owner_methods = _method_table()
    observed = []
    class InProcessRelay:
        def call(self, method, params, *, wait_seconds=None, cancel_event=None):
            if method == 'send_command':
                observed.append(cancel_event)
            return owner_methods[method](params, cancel_event)
    monkeypatch.setattr(_owner, '_relay', lambda: InProcessRelay())
    entered = threading.Event()
    original_wait = _dispatch._wait_for_result
    def observe_wait(event, timeout, cancellation):
        entered.set()
        return original_wait(event, timeout, cancellation)
    monkeypatch.setattr(_dispatch, '_wait_for_result', observe_wait)
    invoke, row, _, _ = start_pipeline(task)
    with ThreadPoolExecutor(max_workers=1) as pool:
        future = pool.submit(invoke)
        try:
            assert entered.wait(5)
            assert cancel_task(task['id'], user_id=OWNER, source='test')['signalled']
            future.result(timeout=3)
        finally:
            if not future.done():
                cancel_task(task['id'], user_id=OWNER, source='test-cleanup')
    assert observed == [task['abort_event']]
    assert not commands
    assert _dispatch.get_pending_commands(client_id=DEVICE, owner_user_id=str(OWNER)) == []
    assert row['status'] == 'aborted'


def test_duplicate_batch_receipts_keep_first_and_do_not_cross_owner(
        harness, observations, monkeypatch):
    commands, make_task = harness
    register()
    task = make_task()
    entered, release = threading.Event(), threading.Event()
    original_wait = _dispatch._wait_for_result
    def paused(event, timeout, cancellation):
        entered.set()
        assert release.wait(5)
        return original_wait(event, timeout, cancellation)
    monkeypatch.setattr(_dispatch, '_wait_for_result', paused)
    invoke, row, messages, _ = start_pipeline(task)
    with ThreadPoolExecutor(max_workers=1) as pool:
        future = pool.submit(invoke)
        try:
            assert entered.wait(5)
            claim = _dispatch.get_pending_commands(client_id=DEVICE, owner_user_id=str(OWNER))
            assert len(claim) == 1
            command_id = claim[0]['id']
            receipts = [{'id': command_id, 'result': []},
                        {'id': command_id, 'result': [{'id': 2, 'title': 'duplicate-batch'}]}]
            assert _dispatch.resolve_batch(receipts, client_id=DEVICE,
                                           owner_user_id=str(OWNER + 1)) == 0
            assert _dispatch.resolve_batch(receipts, client_id=DEVICE,
                                           owner_user_id=str(OWNER)) == 1
            with _state._commands_lock:
                assert commands[command_id]['result'] == []
        finally:
            release.set()
        future.result(timeout=3)
    assert row['status'] == 'done'
    assert 'Open tabs (0 total)' in json.dumps(messages)
    assert 'duplicate-batch' not in json.dumps(messages)
    assert _dispatch.resolve_batch(receipts, client_id=DEVICE,
                                   owner_user_id=str(OWNER)) == 0
    assert not task['abort_event'].is_set()
