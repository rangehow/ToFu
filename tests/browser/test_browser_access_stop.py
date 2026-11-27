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
