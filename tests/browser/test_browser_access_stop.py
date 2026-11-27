"""Synthetic access-domain lookup through real browser dispatch and queue."""
from concurrent.futures import ThreadPoolExecutor, TimeoutError
import json
import threading

import pytest

from lib.browser import dispatch
from lib.browser.queue import _dispatch, _state
from lib.llm.llm_errors import AbortedError
from lib.tasks_pkg.manager.cancellation import cancel_task
from lib.tools.result_envelope import tool_result_error
from tests.browser.test_browser_task_queue_stop import (  # noqa: F401
    DEVICE, OWNER, harness, register,
)

pytestmark = pytest.mark.unit


@pytest.fixture
def access_store(monkeypatch, tmp_path):
    import lib.browser.access as access
    path = tmp_path / 'browser_access.json'
    path.write_text('{}', encoding='utf-8')
    monkeypatch.setattr(access, '_STORE_PATH', str(path))
    return path


def execute(task, *, name='browser_execute_js', args=None):
    return dispatch.execute_browser_tool(name, args or {'tab_id': 12, 'code': '1'},
        client_id=DEVICE, owner_user_id=str(OWNER), cancellation=task['abort_event'])


def test_stopped_before_access_lookup_queues_nothing(harness, access_store):
    commands, make_task = harness
    register()
    task = make_task()
    assert cancel_task(task['id'], user_id=OWNER, source='test')['signalled']
    with pytest.raises(AbortedError):
        execute(task)
    assert not commands
    assert _dispatch.get_pending_commands(client_id=DEVICE, owner_user_id=str(OWNER)) == []


def test_stopped_during_access_lookup_withdraws_the_owned_query(harness, access_store, monkeypatch):
    commands, make_task = harness
    # The real read policy denies this domain: if the old pending query is
    # allowed to reach the fake device, subsequent write access still refuses.
    access_store.write_text(json.dumps({'users': {str(OWNER): {
        'read_denied_domains': ['example.test'], 'write_grants': []}}}))
    register()
    task = make_task()
    waiting, seen = threading.Event(), []
    original_wait = _dispatch._wait_for_result
    def observe(event, timeout, cancellation):
        seen.append(cancellation)
        waiting.set()
        return original_wait(event, timeout, cancellation)
    monkeypatch.setattr(_dispatch, '_wait_for_result', observe)
    with ThreadPoolExecutor(max_workers=1) as pool:
        future = pool.submit(execute, task)
        assert waiting.wait(5)
        with _state._commands_lock:
            assert len(commands) == 1
        assert cancel_task(task['id'], user_id=OWNER, source='test')['signalled']
        try:
            future.result(timeout=1)
            finished = True
        except TimeoutError:
            finished = False
        except AbortedError:
            finished = True
        with _state._commands_lock:
            left_queued = len(commands)
        claims = _dispatch.get_pending_commands(client_id=DEVICE, owner_user_id=str(OWNER))
        if claims:
            assert _dispatch.resolve_command(claims[0]['id'], client_id=DEVICE,
                owner_user_id=str(OWNER), result=[{'id': 12, 'active': True,
                                                   'url': 'https://example.test/'}])
        try:
            result = future.result(timeout=5)
        except AbortedError:
            result = None
    print(f'ACCESS_REPRO token_identity={seen == [task["abort_event"]]} '
          f'finished={finished} queue_after_stop={left_queued} extension_calls={len(claims)} '
          f'original_policy_result={tool_result_error(result).code if result and tool_result_error(result) else "cancelled"}')
    assert seen == [task['abort_event']]
    assert finished and not left_queued and not claims


def test_uncancelled_access_lookup_still_denies_real_policy(harness, access_store, monkeypatch):
    commands, make_task = harness
    access_store.write_text(json.dumps({'users': {str(OWNER): {
        'read_denied_domains': ['example.test'], 'write_grants': []}}}))
    register()
    task = make_task()
    waiting = threading.Event()
    original_wait = _dispatch._wait_for_result
    def observe(event, timeout, cancellation):
        waiting.set()
        return original_wait(event, timeout, cancellation)
    monkeypatch.setattr(_dispatch, '_wait_for_result', observe)
    with ThreadPoolExecutor(max_workers=1) as pool:
        future = pool.submit(execute, task)
        assert waiting.wait(5)
        claim = _dispatch.get_pending_commands(client_id=DEVICE, owner_user_id=str(OWNER))
        assert len(claim) == 1 and claim[0]['type'] == 'list_tabs'
        assert _dispatch.resolve_command(claim[0]['id'], client_id=DEVICE,
            owner_user_id=str(OWNER), result=[{'id': 12, 'active': True,
                                               'url': 'https://example.test/'}])
        result = future.result(timeout=5)
    assert tool_result_error(result).code == 'browser_access_denied'
    assert not commands and not task['abort_event'].is_set()
    assert _dispatch.get_pending_commands(client_id=DEVICE, owner_user_id=str(OWNER)) == []


def test_uncancelled_access_lookup_allows_real_policy_and_normal_read(
        harness, access_store, monkeypatch):
    commands, make_task = harness
    register()
    task = make_task()
    waiting = [threading.Event(), threading.Event()]
    seen = []
    original_wait = _dispatch._wait_for_result
    def observe(event, timeout, cancellation):
        seen.append(cancellation)
        waiting[len(seen) - 1].set()
        return original_wait(event, timeout, cancellation)
    monkeypatch.setattr(_dispatch, '_wait_for_result', observe)
    with ThreadPoolExecutor(max_workers=1) as pool:
        future = pool.submit(execute, task, name='browser_get_history', args={'query': ''})
        for index, response in enumerate(([{'id': 12, 'active': True,
                                             'url': 'https://example.test/'}], [])):
            assert waiting[index].wait(5)
            claim = _dispatch.get_pending_commands(client_id=DEVICE, owner_user_id=str(OWNER))
            assert len(claim) == 1
            assert claim[0]['type'] == ('list_tabs' if index == 0 else 'get_history')
            assert _dispatch.resolve_command(claim[0]['id'], client_id=DEVICE,
                                             owner_user_id=str(OWNER), result=response)
        result = future.result(timeout=5)
    assert 'History (0 entries)' in result
    assert not task['abort_event'].is_set() and not commands


def test_stop_after_approval_before_grant_creates_no_write_authority(harness, access_store):
    import lib.tasks_pkg.tool_dispatch._approval as gate
    from lib.tasks_pkg.tool_display import _build_tool_round_entry
    _, make_task = harness
    task = make_task()
    _, row, _ = _build_tool_round_entry(
        'browser_click', {'tabId': 12, 'selector': '#submit'}, 'click', '{}', 1, False)
    receipts = []
    def approve(_approval_id, timeout, *, owner_user_id, task, on_registered):
        on_registered()
        # The human's decision has won the gate, but the task is stopped
        # before the grant write. The answer cannot mint new write authority.
        task['aborted'] = True
        task['abort_event'].set()
        return True
    import pytest as pytest_module
    monkeypatch = pytest_module.MonkeyPatch()
    monkeypatch.setattr(gate, 'request_write_approval', approve)
    monkeypatch.setattr(gate, 'mint_approval_receipt',
                        lambda *a, **k: receipts.append(a) or True)
    import lib.browser.access as access
    monkeypatch.setattr(
        access, 'browser_tool_access',
        lambda *_a, **_k: pytest_module.fail(
            'a stopped task must not start its grant lookup'))
    try:
        approved, reason = gate._handle_approval(
            task, 'browser_click', {'tabId': 12, 'selector': '#submit'},
            rn=1, round_entry=row, project_path=None, round_num=1,
            model='test-model', cfg={'browserClientId': DEVICE},
            mint_receipt=True)
    finally:
        monkeypatch.undo()
        cancel_task(task['id'], user_id=OWNER, source='test-cleanup')
    assert approved is False and 'aborted' in reason.lower()
    assert receipts == []
    assert json.loads(access_store.read_text()) == {}


def test_stop_after_approval_creates_no_write_authority(
        harness, access_store, monkeypatch):
    import lib.tasks_pkg.tool_dispatch._approval as gate
    _, make_task = harness
    task = make_task()
    register()
    def approve(_approval_id, timeout, *, owner_user_id, task, on_registered):
        on_registered()
        task['aborted'] = True
        task['abort_event'].set()
        return True
    monkeypatch.setattr(gate, 'request_write_approval', approve)
    receipts = []
    monkeypatch.setattr(gate, 'mint_approval_receipt',
                        lambda *a, **k: receipts.append(a) or True)
    from lib.tasks_pkg.tool_display import _build_tool_round_entry
    _, row, _ = _build_tool_round_entry(
        'browser_click', {'tabId': 12, 'selector': '#submit'}, 'click-2', '{}', 1, False)
    row['status'] = 'pending_approval'
    import lib.browser.access as access
    monkeypatch.setattr(
        access, 'browser_tool_access',
        lambda *_a, **_k: pytest.fail(
            'a stopped task must not start its grant lookup'))
    approved, reason = gate._handle_approval(
        task, 'browser_click', {'tabId': 12, 'selector': '#submit'},
        rn=1, round_entry=row, project_path=None, round_num=1,
        model='test-model', cfg={'browserClientId': DEVICE}, mint_receipt=True)
    # The human's prior approval is real; Stop owns the terminal verdict, so
    # no receipt is minted and no write authority is created.
    assert approved is False and 'aborted' in reason.lower()
    assert receipts == [] and json.loads(access_store.read_text()) == {}
    cancel_task(task['id'], user_id=OWNER, source='test-cleanup')


def test_pre_stopped_grant_lookup_creates_no_write_authority(harness, access_store, monkeypatch):
    import lib.browser.access as access
    _, make_task = harness
    task = make_task()
    register()
    monkeypatch.setattr(access, 'is_read_allowed', lambda *_a, **_k: True)
    def domain(*_a, **_k):
        pytest.fail('a stopped task must not start its write-grant lookup')
    monkeypatch.setattr(access, 'browser_tool_domain', domain)
    assert cancel_task(task['id'], user_id=OWNER, source='test')['signalled']
    with pytest.raises(access.BrowserToolCancelled):
        access.browser_tool_access(
            'browser_click', {'tabId': 12, 'selector': '#submit'},
            owner_user_id=str(OWNER), client_id=DEVICE,
            grant_on_success=True, cancellation=task['abort_event'])
    assert json.loads(access_store.read_text()) == {}


def test_turn_pipeline_demotion_refuses_browser_access_after_stop(
        harness, access_store, monkeypatch):
    """The pre-approval demotion and needs-approval branches share one contract."""
    import lib.tasks_pkg.tool_dispatch._pipeline as pipeline
    from lib.tasks_pkg.tool_dispatch._pipeline import _approval_stops_tool_call
    from lib.tasks_pkg.tool_display import _build_tool_round_entry
    _, make_task = harness
    task = make_task()
    task['_attended'] = True
    task['_executionTerminalizing'] = False
    import lib.browser.access as access
    monkeypatch.setattr(access, 'is_read_allowed', lambda *_a, **_k: True)
    monkeypatch.setattr(access, 'browser_tool_domain', lambda *_a, **_k: 'example.test')
    _, row, _ = _build_tool_round_entry(
        'browser_click', {'tabId': 12, 'selector': '#submit'}, 'stop-demote', '{}', 1, False)
    task['toolRounds'] = [row]
    assert cancel_task(task['id'], user_id=OWNER, source='test')['signalled']
    checked = []
    original = access.browser_tool_access
    def observe(*args, **kwargs):
        checked.append(kwargs.get('cancellation'))
        if kwargs.get('cancellation') is None:
            raise access.BrowserWriteAuthorizationRequired('example.test')
        return original(*args, **kwargs)
    monkeypatch.setattr(access, 'browser_tool_access', observe)
    result = _approval_stops_tool_call(
        task=task, fn_name='browser_click',
        fn_args={'tabId': 12, 'selector': '#submit'}, tc_id='stop-demote', rn=1,
        round_entry=row, confirmation_tools={'browser_click'}, write_tools=set(),
        attended=True, auto_apply=False, cfg={'browserClientId': DEVICE},
        project_path=None, round_num=1, model='test-model',
        tool_results={}, idempotent_tools=set(), cache={}, tid='stop-demote')
    assert checked, 'the demotion boundary did not observe the live Stop token'
    assert all(token is task['abort_event'] for token in checked)
    # Stop outside a human dialog is settled by the executor's abort
    # short-circuit, so this policy seam reports "not rejected" and never
    # mints a receipt or dispatches the call.
    assert result is False
    assert not any(task.get('_tool_approval_receipts') or {})
