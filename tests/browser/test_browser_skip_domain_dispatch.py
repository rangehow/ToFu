"""Owner queue must not dispatch browser requests without pre-request ban enforcement."""
import json
import threading

import pytest

import lib
from lib.browser.queue import _dispatch, _operator_ban

pytestmark = pytest.mark.unit


@pytest.fixture
def queue_policy(tmp_path, monkeypatch):
    path = tmp_path / 'server_config.json'
    path.write_text('{}', encoding='utf-8')
    monkeypatch.setattr(_operator_ban, 'config_path', lambda _name: str(path))
    monkeypatch.setattr(lib, '_SAVED_CONFIG', {})
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', set())
    monkeypatch.setattr(_dispatch, '_commands', {})
    monkeypatch.setattr(_dispatch, 'is_extension_connected', lambda *a, **k: True)
    monkeypatch.setattr(_dispatch, '_cleanup_stale', lambda: None)
    def set_bans(entries):
        path.write_text(json.dumps({'search': {'skip_domains_schema': 2,
                                              'skip_domains': entries}}), encoding='utf-8')
    return path, set_bans


def send(command, params=None):
    return _dispatch.send_browser_command(command, params or {}, timeout=2,
                                          client_id='device-a', owner_user_id='41')


@pytest.mark.parametrize('command', [
    'fetch_url', 'fetch_file_to_server', 'research_url', 'navigate',
    'create_tab', 'update_tab', 'download', 'execute_js', 'page_execute',
    'click_element', 'page_click', 'go_back', 'go_forward', 'devtools', 'screenshot_tab',
    'unknown_future_command',
])
def test_banned_policy_refuses_unsafe_command_before_enqueue(queue_policy, command):
    _, set_bans = queue_policy
    set_bans(['localhost'])
    result, error = send(command, {'url': 'http://127.0.0.1/start', 'skipDomains': []})
    assert result is None
    assert 'browser_policy_unenforceable' in error
    assert not _dispatch._commands


@pytest.mark.parametrize('command', ['fetch_url', 'fetch_file_to_server', 'navigate'])
def test_empty_policy_keeps_legacy_extension_dispatch(queue_policy, monkeypatch, command):
    def settle(*_args):
        next(iter(_dispatch._commands.values()))['result'] = {'accepted': True}
        return True
    monkeypatch.setattr(_dispatch, '_wait_for_result', settle)
    assert send(command, {'url': 'https://example.test/'}) == ({'accepted': True}, None)


@pytest.mark.parametrize('command', ['close_tab', 'network_capture_stop', 'list_tabs', 'read_tab'])
def test_cleanup_and_read_only_commands_remain_available(queue_policy, monkeypatch, command):
    _, set_bans = queue_policy
    set_bans(['localhost'])
    def settle(*_args):
        next(iter(_dispatch._commands.values()))['result'] = {'accepted': True}
        return True
    monkeypatch.setattr(_dispatch, '_wait_for_result', settle)
    assert send(command) == ({'accepted': True}, None)


def test_invalid_saved_policy_fails_closed(queue_policy):
    path, _ = queue_policy
    path.write_text('{invalid', encoding='utf-8')
    result, error = send('fetch_url')
    assert result is None
    assert 'browser_policy_unenforceable' in error
    assert not _dispatch._commands


def test_cross_process_saved_policy_change_does_not_resurrect_stale_mirror(queue_policy, monkeypatch):
    path, set_bans = queue_policy
    old_search = {'skip_domains_schema': 2, 'skip_domains': ['old.example']}
    monkeypatch.setattr(lib, '_SAVED_CONFIG', {'search': old_search})
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', {'old.example'})
    set_bans([])
    def settle(*_args):
        next(iter(_dispatch._commands.values()))['result'] = {'accepted': True}
        return True
    monkeypatch.setattr(_dispatch, '_wait_for_result', settle)
    assert send('fetch_url') == ({'accepted': True}, None)


def test_runtime_operator_override_is_not_discarded(queue_policy, monkeypatch):
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', {'runtime.example'})
    assert 'browser_policy_unenforceable' in send('fetch_url')[1]


def test_schema_one_seeded_fetch_skips_are_not_operator_bans(queue_policy, monkeypatch):
    path, _ = queue_policy
    path.write_text(json.dumps({'search': {'skip_domains': ['youtube.com'],
                                           'fetch_skip_domains': ['other.example']}}))
    def settle(*_args):
        next(iter(_dispatch._commands.values()))['result'] = {'accepted': True}
        return True
    monkeypatch.setattr(_dispatch, '_wait_for_result', settle)
    assert send('fetch_url') == ({'accepted': True}, None)


@pytest.mark.parametrize('entry', [
    'EXAMPLE.com', 'example.com/private', 'example.com/*/name',
    '*/**/name', '例子.测试', 'xn--fsqu00a.xn--0zwm56d', 'example.com:8080/private',
])
def test_unenforceable_policy_fails_closed_for_each_canonical_rule_form(queue_policy, entry):
    _, set_bans = queue_policy
    set_bans([entry])
    result, error = send('fetch_url', {'url': 'https://unrelated.example/'})
    assert result is None and 'browser_policy_unenforceable' in error


def test_operator_ban_is_not_avoidable_by_selecting_another_owner(queue_policy):
    _, set_bans = queue_policy
    set_bans(['example.test/private'])
    for owner, device in [('41', 'device-a'), ('42', 'device-b')]:
        result, error = _dispatch.send_browser_command(
            'fetch_url', {'url': 'https://different.test/', 'skipDomains': []}, timeout=2,
            client_id=device, owner_user_id=owner)
        assert result is None and 'browser_policy_unenforceable' in error
    assert not _dispatch._commands


def test_concurrent_owners_are_isolated_and_recover_after_shared_ban_clears(queue_policy, monkeypatch):
    _, set_bans = queue_policy
    set_bans(['localhost'])
    pairs = [('41', 'device-a'), ('42', 'device-b')]
    barrier = threading.Barrier(3)
    blocked = {}

    def denied(owner, device):
        barrier.wait(timeout=5)
        blocked[owner] = _dispatch.send_browser_command(
            'fetch_url', {'url': 'http://127.0.0.1/start', 'skipDomains': []},
            timeout=5, client_id=device, owner_user_id=owner)

    threads = [threading.Thread(target=denied, args=pair) for pair in pairs]
    for thread in threads:
        thread.start()
    barrier.wait(timeout=5)
    for thread in threads:
        thread.join(5)
        assert not thread.is_alive()
    assert all(result is None and 'browser_policy_unenforceable' in error
               for result, error in blocked.values())
    assert set(blocked) == {'41', '42'} and not _dispatch._commands

    set_bans([])
    queued = {owner: threading.Event() for owner, _ in pairs}
    monkeypatch.setattr(_dispatch, '_wake_async_waiters',
                        lambda _client, owner: queued[owner].set())
    completed = {}
    def allowed(owner, device):
        completed[owner] = _dispatch.send_browser_command(
            'fetch_url', {'url': f'http://127.0.0.1/{owner}'}, timeout=5,
            client_id=device, owner_user_id=owner)
    threads = [threading.Thread(target=allowed, args=pair) for pair in pairs]
    for thread in threads:
        thread.start()
    try:
        assert all(event.wait(5) for event in queued.values())
        assert _dispatch.get_pending_commands(client_id='device-a', owner_user_id='42') == []
        assert _dispatch.get_pending_commands(client_id='device-b', owner_user_id='41') == []
        claims = {}
        for owner, device in pairs:
            commands = _dispatch.get_pending_commands(client_id=device, owner_user_id=owner)
            assert len(commands) == 1 and commands[0]['params']['url'].endswith('/' + owner)
            claims[owner] = commands[0]['id']
        assert claims['41'] != claims['42']
        assert not _dispatch.resolve_command(claims['41'], client_id='device-b',
                                             owner_user_id='42', result={'owner': '42'})
        for owner, device in pairs:
            assert _dispatch.resolve_command(claims[owner], client_id=device,
                                             owner_user_id=owner, result={'owner': owner})
        for thread in threads:
            thread.join(5)
            assert not thread.is_alive()
        assert completed == {'41': ({'owner': '41'}, None), '42': ({'owner': '42'}, None)}
    finally:
        with _dispatch._commands_lock:
            for command in list(_dispatch._commands.values()):
                command['event'].set()
        for thread in threads:
            thread.join(5)


def test_policy_updated_after_enqueue_is_rechecked_before_delivery(queue_policy, monkeypatch):
    _, set_bans = queue_policy
    queued = threading.Event()
    monkeypatch.setattr(_dispatch, '_wake_async_waiters', lambda *_: queued.set())
    result = []
    thread = threading.Thread(target=lambda: result.append(send('fetch_url')))
    thread.start()
    try:
        assert queued.wait(2), 'the initially permitted command was not queued'
        set_bans(['localhost'])
        assert _dispatch.get_pending_commands(client_id='device-a', owner_user_id='42') == []
        assert not next(iter(_dispatch._commands.values()))['event'].is_set()
        assert _dispatch.get_pending_commands(client_id='device-a', owner_user_id='41') == []
        thread.join(2)
        assert not thread.is_alive()
        assert result and result[0][0] is None
        assert 'browser_policy_unenforceable' in result[0][1]
    finally:
        for command in list(_dispatch._commands.values()):
            command['event'].set()
        thread.join(2)
