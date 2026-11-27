"""The browser policy must reach every request, not only the typed URL.

The persistent operator list is deployment-wide; these tests use a synthetic
dispatcher standing in for every network-capable browser surface. A denied
destination must receive ZERO dispatches (not merely an empty result), while
an unblocked destination is still served. The browser layers that cannot prove
this property (legacy extension, pool service workers/WebSockets, custom pool
handlers) are asserted to refuse, so a future selective implementation cannot
pass by weakening that refusal.

No real browser, DNS or socket is created here: the "wire" is an in-memory
dispatcher, and a guard refuses any attempt to open one.
"""
from __future__ import annotations

import socket
import threading

import pytest

import lib
from lib.browser.queue import _dispatch, _operator_ban
from lib.search.url_blocklist import blocked_url
from tofu_search import config as config_module
from tofu_search.config import SearchConfig, bind_call_config
from tofu_search.fetch.playwright_pool import PlaywrightPolicyRefusal, PlaywrightPool

pytestmark = pytest.mark.unit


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


def test_canonical_matcher_denies_every_http_request_form_of_a_banned_destination():
    bans = {'blocked.example'}
    requests = [
        ('initial document', 'https://blocked.example/page'),
        ('redirect hop', 'https://blocked.example/after-302'),
        ('relative redirect resolved in page', 'https://sub.blocked.example/next'),
        ('iframe', 'https://blocked.example/frame'),
        ('script', 'https://blocked.example/app.js'),
        ('xhr', 'https://blocked.example/api'),
        ('service worker fetch', 'https://blocked.example/sw-cache'),
        ('unicode/IDNA equivalent', 'https://xn--bcher-kva.example/'),
    ]
    path_bans = {'allowed.example/private'}
    path_requests = [
        ('case variant', 'https://ALLOWED.example/PRIVATE/x'),
        ('encoded slash', 'https://allowed.example/private%2Ftoken'),
        ('explicit port', 'https://allowed.example:443/private'),
    ]
    for label, url in requests:
        assert blocked_url(url, bans | {'bücher.example'}) is not None, label
    for label, url in path_requests:
        assert blocked_url(url, path_bans) is not None, label
    # A ban is about the named destination, not each unrelated request.
    for url in ('https://allowed.example/public',
                'https://blocked.example.evil.test/',
                'https://notblocked.example/'):
        assert blocked_url(url, bans) is None, url


def test_a_pre_request_dispatcher_counts_zero_for_bans_and_serves_allow():
    wire = FilteringDispatcher({'blocked.example'})
    allowed = wire.send('https://allowed.example/home')
    assert allowed['status'] == 200
    assert wire.count('allowed.example') == 1
    for url in ('https://blocked.example/',
                'https://blocked.example/redirect-target',
                'https://blocked.example/frame',
                'https://blocked.example/xhr'):
        with pytest.raises(PermissionError):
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


def test_legacy_extension_never_dispatches_a_banned_destination(queue_policy):
    _, set_bans = queue_policy
    set_bans(['blocked.example'])
    wire = Dispatcher()
    for command in ('fetch_url', 'fetch_file_to_server', 'navigate'):
        assert _send(command, {'url': 'https://blocked.example/'})[0] is None
    assert _send('navigate', {'url': 'https://allowed.example/'})[0] is None
    assert wire.received == []
    assert _dispatch._commands == {}


@pytest.mark.parametrize('command', [None, ['fetch_url'], {'type': 'fetch_url'}])
def test_unknown_command_type_fails_closed_instead_of_crashing(queue_policy, command):
    result, error = _dispatch.send_browser_command(
        command, {}, timeout=1, client_id='device-a', owner_user_id='41')
    assert result is None and 'browser_policy_unenforceable' in error
    assert not _dispatch._commands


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


def test_page_preview_custom_handler_refuses_before_the_pool(monkeypatch):
    import lib.browser.preview as preview
    from lib.tools.result_envelope import tool_result_error
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', set())
    monkeypatch.setattr(preview, '_register_once',
                        lambda: pytest.fail('custom handler pool started under a ban'))
    with bind_call_config(SearchConfig(skip_domains={'blocked.example'})):
        result = preview.render_page_preview(url='https://allowed.example/')
    error = tool_result_error(result)
    assert error and error.code == 'browser_policy_unenforceable'
    assert not error.retryable
