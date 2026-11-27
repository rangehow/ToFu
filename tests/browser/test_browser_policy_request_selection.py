"""The browser policy must reach every request, not only the typed URL.

The persistent operator list is deployment-wide; these tests use a synthetic
dispatcher standing in for every network-capable browser surface. A denied
destination must receive ZERO dispatches (not merely an empty result), while
an unblocked destination is still served. The legacy extension and the pool's
built-in fetch kinds are asserted to refuse; the one production custom handler,
``page_preview``, is separately verified. Other third-party/custom pool handlers
are not covered by these tests and must enforce their own policy.

These tests only replace Python socket names; that is not an OS/process
isolation boundary. The recorded run additionally used an external,
author-supplied ``sitecustomize`` guard under ``env -i`` and a scratch data
root, described in the evidence document. No real browser or external network
is part of these cases.
"""
from __future__ import annotations

import json
import socket
import threading
import time

import pytest

import lib
from lib.browser.queue import _dispatch, _operator_ban
from lib.search.url_blocklist import blocked_url
from tofu_search import config as config_module
from tofu_search.config import SearchConfig, bind_call_config
from tofu_search.fetch.playwright_pool import PlaywrightPolicyRefusal, PlaywrightPool

pytestmark = pytest.mark.unit

# The nine hosts every pre-split writer seeded as fetch-quality defaults. A
# schema-1 list (no schema key) drops exactly these; an operator entry remains.
SCHEMA_1_SEEDED = [
    'discord.com', 'facebook.com', 'instagram.com', 'linkedin.com',
    'tiktok.com', 'twitter.com', 'x.com', 'youtu.be', 'youtube.com',
]


@pytest.fixture(autouse=True)
def _restore_package_config():
    saved = config_module._global_config
    try:
        yield
    finally:
        config_module._global_config = saved


class DeniedNetwork(AssertionError):
    """A test tried to open a real network endpoint."""


@pytest.fixture(autouse=True)
def no_real_network(monkeypatch):
    def refuse(*_args, **_kwargs):
        raise DeniedNetwork('this test has no network: use the dispatcher')
    for name in ('socket', 'create_connection', 'getaddrinfo', 'socketpair'):
        monkeypatch.setattr(socket, name, refuse)


class Dispatcher:
    """The only place a synthetic request can arrive; counts by (host, path)."""

    def __init__(self):
        self.received = []
        self._lock = threading.Lock()

    def send(self, url):
        from urllib.parse import urlsplit
        parts = urlsplit(url)
        with self._lock:
            self.received.append((parts.hostname, parts.path or '/'))
        return {'status': 200, 'body': 'synthetic'}

    def count(self, host):
        with self._lock:
            return sum(1 for observed, _path in self.received if observed == host)


class RefusingCommands(dict):
    """Fails at the first mapping mutation after admission.

    The positive path never reaches this; a fail-open therefore cannot return
    a claimed command to the caller.
    """

    def __setitem__(self, key, value):
        raise AssertionError('command insertion attempted')


class FilteringDispatcher(Dispatcher):
    """Demonstrates the required property: a ban is checked before dispatch.

    This is the shape a future browser transport must provide; it is not used
    as evidence that the current browser can do it.
    """

    def __init__(self, bans):
        super().__init__()
        self.bans = set(bans)

    def send(self, url):
        if blocked_url(url, self.bans) is not None:
            raise PermissionError(f'blocked by operator policy: {url}')
        return super().send(url)


BLOCKED_REQUEST_FORMS = [
    ('initial document', 'https://blocked.example/page'),
    ('post-redirect target URL (synthetic)', 'https://blocked.example/after-302'),
    ('relative target after client resolution (synthetic)', 'https://sub.blocked.example/next'),
    ('iframe request URL (synthetic)', 'https://blocked.example/frame'),
    ('script request URL (synthetic)', 'https://blocked.example/app.js'),
    ('xhr request URL (synthetic)', 'https://blocked.example/api'),
    ('service-worker request URL (synthetic)', 'https://blocked.example/sw-cache'),
    ('unicode/IDNA equivalent', 'https://xn--bcher-kva.example/'),
]


def test_canonical_matcher_denies_every_http_request_form_of_a_banned_destination():
    bans = {'blocked.example'}
    path_bans = {'allowed.example/private'}
    path_requests = [
        ('case variant', 'https://ALLOWED.example/PRIVATE/x'),
        ('encoded slash', 'https://allowed.example/private%2Ftoken'),
        ('explicit port', 'https://allowed.example:443/private'),
    ]
    for label, url in BLOCKED_REQUEST_FORMS:
        assert blocked_url(url, bans | {'bücher.example'}) is not None, label
    for label, url in path_requests:
        assert blocked_url(url, path_bans) is not None, label
    # A ban is about the named destination, not each unrelated request.
    for url in ('https://allowed.example/public',
                'https://blocked.example.evil.test/',
                'https://notblocked.example/'):
        assert blocked_url(url, bans) is None, url


def test_a_pre_request_dispatcher_counts_zero_for_bans_and_serves_allow():
    wire = FilteringDispatcher({'blocked.example', 'bücher.example'})
    allowed = wire.send('https://allowed.example/home')
    assert allowed['status'] == 200
    assert wire.count('allowed.example') == 1
    for label, url in BLOCKED_REQUEST_FORMS:
        with pytest.raises(PermissionError, match='blocked by operator policy'):
            wire.send(url)
    assert wire.count('blocked.example') == 0
    assert [host for host, _path in wire.received] == ['allowed.example']


def test_a_policy_change_applies_to_the_next_redirect_hop():
    wire = FilteringDispatcher(set())
    wire.send('https://allowed.example/start')
    # The page redirects after the operator adds a ban. The next request must
    # not be sent merely because the earlier one was admitted.
    wire.bans.add('blocked.example')
    with pytest.raises(PermissionError):
        wire.send('https://blocked.example/after-302')
    assert wire.count('blocked.example') == 0
    wire.bans.clear()
    wire.send('https://blocked.example/after-clear')
    assert wire.count('blocked.example') == 1


def test_non_http_channels_are_outside_the_matcher_and_need_whole_browser_refusal():
    # The canonical policy is explicitly HTTP(S)-only. A WebSocket upgrade to
    # the same banned host therefore does not produce a match, and UDP/WebRTC
    # is not URL-addressed at all. This is exactly why an ordinary browser is
    # refused wholesale while a ban exists instead of starting and relying on
    # a per-request route.
    assert blocked_url('wss://blocked.example/socket', {'blocked.example'}) is None
    assert blocked_url('ws://blocked.example/socket', {'blocked.example'}) is None


# ── current browser layers: what they actually prove ────────────────────

@pytest.fixture
def queue_policy(tmp_path, monkeypatch):
    path = tmp_path / 'server_config.json'
    path.write_text('{"search": {"skip_domains_schema": 2, "skip_domains": []}}')
    monkeypatch.setattr(_operator_ban, 'config_path', lambda _name: str(path))
    monkeypatch.setattr(lib, '_SAVED_CONFIG', {})
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', set())
    monkeypatch.setattr(_dispatch, '_commands', {})
    monkeypatch.setattr(_dispatch, 'is_extension_connected', lambda *a, **k: True)
    monkeypatch.setattr(_dispatch, '_cleanup_stale', lambda: None)

    def set_bans(entries):
        path.write_text('{"search": {"skip_domains_schema": 2, "skip_domains": '
                        + repr(list(entries)).replace("'", '"') + '}}')

    return path, set_bans


def _send(command, params=None):
    return _dispatch.send_browser_command(
        command, params or {}, timeout=1, client_id='device-a', owner_user_id='41')


def _dispatch_allowed(monkeypatch, url='https://allowed.example/'):
    calls = []

    def settle(_event, timeout, _cancel):
        calls.append(timeout)
        next(iter(_dispatch._commands.values()))['result'] = {'accepted': True}
        return True

    monkeypatch.setattr(_dispatch, '_wait_for_result', settle)
    return _send('fetch_url', {'url': url}), calls


def test_stop_during_policy_read_is_rechecked_before_claim(queue_policy, monkeypatch):
    _, _ = queue_policy
    cancel = threading.Event()
    command_id = 'synthetic-stop-during-policy-read'
    command = {
        'id': command_id, 'type': 'fetch_url', 'params': {},
        'event': threading.Event(), 'result': None, 'error': None,
        'created_at': time.time(), 'picked_up': False,
        'target_client': 'device-a', 'claimed_client_id': '',
        'claimed_owner_user_id': '', 'timeout': 30, 'cancelled': False,
        'cancel_event': cancel, 'owner_user_id': '41',
    }
    with _dispatch._commands_lock:
        _dispatch._commands[command_id] = command
    calls = []

    def read_policy(_command):
        calls.append(True)
        cancel.set()  # Stop arrives while the policy read is in progress.
        return None

    monkeypatch.setattr(_dispatch, 'browser_command_policy_refusal', read_policy)
    assert _dispatch.get_pending_commands(
        client_id='device-a', owner_user_id='41') == []
    assert calls == [True]
    assert command['picked_up'] is False
    assert command['cancelled'] is True
    assert command['error'] == 'Browser command cancelled'
    assert command['event'].is_set()


def test_policy_read_past_caller_deadline_cannot_claim(queue_policy, monkeypatch):
    _, _ = queue_policy
    entered, release = threading.Event(), threading.Event()
    started = time.monotonic()
    outcome = []
    sender = threading.Thread(target=lambda: outcome.append(
        _dispatch.send_browser_command(
            'fetch_url', {'url': 'https://allowed.example/'}, timeout=1,
            client_id='device-a', owner_user_id='41')))
    sender.start()
    try:
        deadline = time.monotonic() + 3
        while not _dispatch._commands and time.monotonic() < deadline:
            time.sleep(0.01)
        assert _dispatch._commands

        def slow_policy(_command):
            entered.set()
            assert release.wait(5)
            return None

        monkeypatch.setattr(_dispatch, 'browser_command_policy_refusal', slow_policy)
        claims = []
        claimer = threading.Thread(target=lambda: claims.append(
            _dispatch.get_pending_commands(
                client_id='device-a', owner_user_id='41')))
        claimer.start()
        try:
            assert entered.wait(2)
            assert sender.is_alive(), 'sender timed out before the claim entered policy read'
            # The caller's timeout path needs the queue lock this claim holds,
            # so let its original deadline pass before releasing the policy read.
            while time.monotonic() < started + 1.2:
                time.sleep(0.01)
            release.set()
            claimer.join(3)
            sender.join(3)
            assert not claimer.is_alive() and not sender.is_alive()
        finally:
            release.set()
            claimer.join(3)
            sender.join(3)
        assert claims == [[]]
        assert outcome and outcome[0][0] is None
        assert 'timed out' in outcome[0][1]
        assert _dispatch._commands == {}
    finally:
        release.set()
        sender.join(3)
        with _dispatch._commands_lock:
            for command in _dispatch._commands.values():
                command['event'].set()


def test_legacy_extension_never_dispatches_a_banned_destination(queue_policy, monkeypatch):
    _, set_bans = queue_policy
    set_bans(['blocked.example'])
    commands = RefusingCommands()
    monkeypatch.setattr(_dispatch, '_commands', commands)
    # A refusal must be reached before the queue mapping and before any
    # command can be returned. A real timeout also returns None, so the error
    # must be the exact typed policy refusal.
    for command in ('fetch_url', 'fetch_file_to_server', 'navigate'):
        result, error = _send(command, {'url': 'https://blocked.example/'})
        assert result is None
        assert error.startswith('browser_policy_unenforceable:')
        assert 'cannot guarantee blocking redirects and subresources' in error
        assert 'timed out' not in error
    result, error = _send('navigate', {'url': 'https://allowed.example/'})
    assert result is None
    assert error.startswith('browser_policy_unenforceable:')
    assert commands == {}


def test_removing_the_refusal_fails_at_mapping_insertion(queue_policy, monkeypatch):
    """Negative control: fail-open stops at the first mapping insertion."""
    _, set_bans = queue_policy
    set_bans(['blocked.example'])
    commands = RefusingCommands()
    monkeypatch.setattr(_dispatch, '_commands', commands)
    monkeypatch.setattr(_dispatch, 'browser_command_policy_refusal', lambda _command: None)
    with pytest.raises(AssertionError, match='command insertion attempted'):
        _send('fetch_url', {'url': 'https://blocked.example/'})
    assert commands == {}


@pytest.mark.parametrize('document', [
    {},
    {'search': None},
    {'search': {}},
    {'search': {'skip_domains': []}},
    {'search': {'skip_domains': [], 'skip_domains_schema': 2}},
    {'search': {'skip_domains_schema': 2}},
    {'search': {'skip_domains': SCHEMA_1_SEEDED}},
])
def test_legal_absent_empty_and_schema1_defaults_still_dispatch(
        queue_policy, monkeypatch, document):
    path, _ = queue_policy
    path.write_text(json.dumps(document))
    outcome, calls = _dispatch_allowed(monkeypatch)
    assert outcome == ({'accepted': True}, None)
    assert calls


def test_schema1_operator_entry_survives_migration_and_refuses(queue_policy, monkeypatch):
    path, _ = queue_policy
    path.write_text(json.dumps({'search': {
        'skip_domains': SCHEMA_1_SEEDED + ['blocked.example']}}))
    commands = RefusingCommands()
    monkeypatch.setattr(_dispatch, '_commands', commands)
    result, error = _send('fetch_url', {'url': 'https://allowed.example/'})
    assert result is None
    assert error == _operator_ban._REFUSAL
    assert commands == {}


@pytest.mark.parametrize('document', [
    {'search': 'not-an-object'},
    {'search': []},
    {'search': {'skip_domains': 'blocked.example'}},
    {'search': {'skip_domains': None}},
    {'search': {'skip_domains': 1}},
    {'search': {'skip_domains': [123]}},
    {'search': {'skip_domains': [None]}},
    {'search': {'skip_domains': [], 'skip_domains_schema': '2'}},
    {'search': {'skip_domains': [], 'skip_domains_schema': True}},
    {'search': {'skip_domains': [], 'skip_domains_schema': 1}},
    {'search': {'skip_domains': [], 'skip_domains_schema': 3}},
    {'search': {'skip_domains_schema': 3}},
    {'search': {'skip_domains_schema': '2'}},
    {'search': {'skip_domains_schema': 3, 'skip_domains': SCHEMA_1_SEEDED}},
])
def test_uninterpretable_saved_policy_refuses_before_side_effects(
        queue_policy, monkeypatch, document):
    path, _ = queue_policy
    path.write_text(json.dumps(document))
    commands = RefusingCommands()
    monkeypatch.setattr(_dispatch, '_commands', commands)
    result, error = _send('fetch_url', {'url': 'https://allowed.example/'})
    assert result is None
    assert error == _operator_ban._REFUSAL
    assert commands == {}


def test_uninterpretable_prior_snapshot_refuses_before_side_effects(queue_policy, monkeypatch):
    path, _ = queue_policy
    path.write_text(json.dumps({'search': {'skip_domains': []}}))
    monkeypatch.setattr(lib, '_SAVED_CONFIG', {'search': {'skip_domains': 'bad.example'}})
    commands = RefusingCommands()
    monkeypatch.setattr(_dispatch, '_commands', commands)
    result, error = _send('fetch_url', {'url': 'https://allowed.example/'})
    assert result is None and error == _operator_ban._REFUSAL
    assert commands == {}


def test_uninterpretable_runtime_override_refuses_before_side_effects(queue_policy, monkeypatch):
    path, _ = queue_policy
    path.write_text(json.dumps({'search': {'skip_domains': []}}))
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', 'bad.example')
    commands = RefusingCommands()
    monkeypatch.setattr(_dispatch, '_commands', commands)
    result, error = _send('fetch_url', {'url': 'https://allowed.example/'})
    assert result is None and error == _operator_ban._REFUSAL
    assert commands == {}


def test_malformed_policy_after_enqueue_refuses_before_claim(queue_policy, monkeypatch):
    path, _ = queue_policy
    queued = threading.Event()
    monkeypatch.setattr(_dispatch, '_wake_async_waiters', lambda *_a: queued.set())
    outcome = []
    thread = threading.Thread(target=lambda: outcome.append(
        _send('fetch_url', {'url': 'https://allowed.example/'})))
    thread.start()
    try:
        assert queued.wait(2)
        path.write_text(json.dumps({'search': {'skip_domains': 'blocked.example'}}))
        assert _dispatch.get_pending_commands(
            client_id='device-a', owner_user_id='41') == []
        thread.join(2)
        assert not thread.is_alive()
        assert outcome == [(None, _operator_ban._REFUSAL)]
        assert _dispatch._commands == {}
    finally:
        for command in list(_dispatch._commands.values()):
            command['event'].set()
        thread.join(2)


@pytest.mark.parametrize('command', [None, ['fetch_url'], {'type': 'fetch_url'}])
def test_unknown_command_type_fails_closed_instead_of_crashing(queue_policy, command, monkeypatch):
    commands = RefusingCommands()
    monkeypatch.setattr(_dispatch, '_commands', commands)
    result, error = _dispatch.send_browser_command(
        command, {}, timeout=1, client_id='device-a', owner_user_id='41')
    assert result is None
    assert error.startswith('browser_policy_unenforceable:')
    assert commands == {}


def test_legacy_extension_still_dispatches_when_no_ban_exists(queue_policy, monkeypatch):
    monkeypatch.setattr(_dispatch, '_wait_for_result',
                        lambda *_a: next(iter(_dispatch._commands.values())).update(
                            result={'accepted': True}) or True)
    result, error = _send('fetch_url', {'url': 'https://allowed.example/'})
    assert (result, error) == ({'accepted': True}, None)


@pytest.mark.parametrize('kind', ['fetch', 'auth_fetch', 'auth_search'])
def test_pool_refuses_before_browser_acquisition_with_any_ban(kind, monkeypatch):
    import tofu_search.fetch.playwright_pool as pool_module
    monkeypatch.setattr(pool_module, 'HAS_PLAYWRIGHT', True)
    pool = PlaywrightPool()
    monkeypatch.setattr(pool, '_get_runtime',
                        lambda: pytest.fail('browser runtime acquired for a banned call'))
    with bind_call_config(SearchConfig(skip_domains={'blocked.example'})):
        with pytest.raises(PlaywrightPolicyRefusal) as refusal:
            if kind == 'fetch':
                pool.fetch('https://allowed.example/')
            else:
                pool.submit_task(kind, {'url': 'https://allowed.example/'})
    assert refusal.value.reason == 'browser_policy_unenforceable'
    assert pool._runtime is None


def test_pool_allows_an_empty_policy_past_admission(monkeypatch):
    import tofu_search.fetch.playwright_pool as pool_module
    monkeypatch.setattr(pool_module, 'HAS_PLAYWRIGHT', True)
    monkeypatch.setattr(config_module, '_global_config', SearchConfig(skip_domains=set()))
    pool = PlaywrightPool()

    class RuntimeReached(Exception):
        pass

    monkeypatch.setattr(pool, '_get_runtime', lambda: (_ for _ in ()).throw(RuntimeReached))
    with bind_call_config(SearchConfig(skip_domains=set())):
        with pytest.raises(RuntimeReached):
            pool.fetch('https://allowed.example/')


@pytest.fixture
def preview_policy(tmp_path, monkeypatch):
    import lib.config_dir
    store = tmp_path / 'server_config.json'
    store.write_text('{"search": {"skip_domains_schema": 2, "skip_domains": []}}')
    monkeypatch.setattr(lib.config_dir, 'config_path', lambda _name: str(store))
    monkeypatch.setattr(lib, '_SAVED_CONFIG', {})
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', set())
    return store


class _PreviewCall:
    def __init__(self, result):
        self._result = result

    def result(self, timeout=None):
        return self._result


class _PreviewPool:
    def __init__(self):
        self.submitted = []

    def ensure_ready(self):
        return True

    def submit_task(self, kind, payload):
        self.submitted.append((kind, dict(payload)))
        return _PreviewCall({
            'ok': True, 'screenshot': b'\xff\xd8\xff' + b'1' * 256,
            'title': 'synthetic', 'url': 'http://tofu-preview.invalid/plain.html',
            'console': [], 'page_errors': [], 'failed_requests': [],
            'missing_files': [], 'blocked_external': [], 'nav_error': None,
            'viewport': [1280, 800], 'elapsed_s': 0.1,
        })


def _install_preview_pool(monkeypatch):
    import lib.browser.preview as preview
    import tofu_search
    pool = _PreviewPool()
    monkeypatch.setattr(preview, '_register_once', lambda: None)
    monkeypatch.setattr(tofu_search, 'get_playwright_pool', lambda: pool)
    return pool


def test_page_preview_allows_passive_local_document_under_ban(
        preview_policy, tmp_path, monkeypatch):
    import lib.browser.preview as preview
    pool = _install_preview_pool(monkeypatch)
    document = b'<!doctype html><title>local</title><h1>Offline</h1>'
    (tmp_path / 'plain.html').write_bytes(document)
    with bind_call_config(SearchConfig(skip_domains={'blocked.example'})):
        result = preview.render_page_preview(
            project_path=str(tmp_path), path='plain.html')
    assert result.get('__screenshot__') is True
    assert len(pool.submitted) == 1
    kind, payload = pool.submitted[0]
    assert kind == 'page_preview'
    assert payload['offline_static_content'] == document


@pytest.mark.parametrize('document', [
    {},
    {'search': None},
    {'search': {}},
    {'search': {'skip_domains': []}},
    {'search': {'skip_domains': [], 'skip_domains_schema': 2}},
    {'search': {'skip_domains_schema': 2}},
    {'search': {'skip_domains': SCHEMA_1_SEEDED}},
])
def test_page_preview_legal_policies_still_render(preview_policy, monkeypatch, document):
    import lib.browser.preview as preview
    preview_policy.write_text(json.dumps(document))
    pool = _install_preview_pool(monkeypatch)
    with bind_call_config(SearchConfig(skip_domains=set())):
        result = preview.render_page_preview(url='https://allowed.example/')
    assert result.get('__screenshot__') is True
    assert len(pool.submitted) == 1


@pytest.mark.parametrize('document', [
    {'search': {'skip_domains_schema': 3}},
    {'search': {'skip_domains_schema': '2'}},
    {'search': {'skip_domains_schema': True}},
    {'search': {'skip_domains_schema': 3, 'skip_domains': SCHEMA_1_SEEDED}},
    {'search': {'skip_domains_schema': 2, 'skip_domains': 'blocked.example'}},
])
def test_page_preview_refuses_unsupported_or_malformed_policy_schema(
        preview_policy, monkeypatch, document):
    import lib.browser.preview as preview
    from lib.tools.result_envelope import tool_result_error
    preview_policy.write_text(json.dumps(document))
    pool = _install_preview_pool(monkeypatch)
    monkeypatch.setattr(preview, '_register_once',
                        lambda: pytest.fail('preview pool started for corrupt policy'))
    with bind_call_config(SearchConfig(skip_domains=set())):
        result = preview.render_page_preview(url='https://allowed.example/')
    error = tool_result_error(result)
    assert error and error.code == 'browser_policy_unenforceable'
    assert not error.retryable
    assert pool.submitted == []


def test_page_preview_schema1_operator_entry_refuses(preview_policy, monkeypatch):
    import lib.browser.preview as preview
    from lib.tools.result_envelope import tool_result_error
    preview_policy.write_text(json.dumps({'search': {
        'skip_domains': SCHEMA_1_SEEDED + ['blocked.example']}}))
    pool = _install_preview_pool(monkeypatch)
    monkeypatch.setattr(preview, '_register_once',
                        lambda: pytest.fail('preview pool started for schema-1 ban'))
    with bind_call_config(SearchConfig(skip_domains=set())):
        result = preview.render_page_preview(url='https://allowed.example/')
    error = tool_result_error(result)
    assert error and error.code == 'browser_policy_unenforceable'
    assert pool.submitted == []


@pytest.mark.parametrize('mode', ['url', 'script'])
def test_page_preview_refuses_url_and_active_local_document(
        preview_policy, tmp_path, monkeypatch, mode):
    import lib.browser.preview as preview
    from lib.tools.result_envelope import tool_result_error
    pool = _install_preview_pool(monkeypatch)
    monkeypatch.setattr(preview, '_register_once',
                        lambda: pytest.fail('preview pool started under a ban'))
    if mode == 'script':
        (tmp_path / 'active.html').write_text(
            '<script>window.open("http://127.0.0.1:9/")</script>')
        call = lambda: preview.render_page_preview(
            project_path=str(tmp_path), path='active.html')
    else:
        call = lambda: preview.render_page_preview(url='https://allowed.example/')
    with bind_call_config(SearchConfig(skip_domains={'blocked.example'})):
        result = call()
    error = tool_result_error(result)
    assert error and error.code == 'browser_policy_unenforceable'
    assert not error.retryable
    assert pool.submitted == []
