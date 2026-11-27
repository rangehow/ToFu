"""Shared synthetic rig for explicit and collected fetch-cache security specs.

This support module is not itself a collected contract. Both explicit forensic
specs and collected product tests use its real MCP/host and search entry points,
the real fetch pipeline and an isolated ``_FetchCache`` instance.

The A/B markers, owner ids, devices and cookie labels are synthetic. Sockets and
DNS are fail-closed. No real credential or network is used.
"""
from __future__ import annotations

import json
import socket
from types import SimpleNamespace

import anyio
import pytest

pytestmark = pytest.mark.unit

URL = 'https://owner-scope.invalid/private.txt'
MARKERS = {'A': 'SYNTHETIC_A_ONLY_4861', 'B': 'SYNTHETIC_B_ONLY_7294'}
PUBLIC = 'SYNTHETIC_PUBLIC_VERSION'
IDS = {'A': '101', 'B': '202'}
OWNERS = {value: key for key, value in IDS.items()}


@pytest.fixture
def rig(monkeypatch):
    # Import the host bridge first: its normal install must not replace our
    # request-bound fake ports after they have been set up.
    from lib.tasks_pkg.handlers.search import _core as host_core
    from lib.search.browser_scope import SearchBrowserBinding, current_browser_identity
    from tofu_search._provider_scope import ProviderBinding, auth_source_scope, browser_scope
    from tofu_search.config import SearchConfig, bind_call_config
    from tofu_search.fetch import cache as cache_module, core, http, utils
    from tofu_search.fetch.http import BrowserFetchResult, HttpError
    from tofu_search.fetch import playwright_pool
    from tofu_search.mcp_server._bridge import shutdown_bridge
    from tofu_search.mcp_server.server import build_server

    # Fail closed on accidental networking, even if a new fallback is added.
    def forbidden_network(*_args, **_kwargs):
        raise AssertionError('forensic fixture forbids all network access')
    monkeypatch.setattr(socket.socket, 'connect', forbidden_network)
    monkeypatch.setattr(socket.socket, 'connect_ex', forbidden_network)
    monkeypatch.setattr(socket, 'getaddrinfo', forbidden_network)

    cache = utils._FetchCache(ttl=600, max_size=200, name='scope-forensics')
    monkeypatch.setattr(core, '_fetch_cache', cache)
    monkeypatch.setattr(http, '_fetch_cache', cache)
    # Fixed cache clock only: don't replace process-wide time.time().
    real_time = utils.time
    class CacheClock:
        time = staticmethod(lambda: 1700000000.0)
        def __getattr__(self, name):
            return getattr(real_time, name)
    clock = CacheClock()
    monkeypatch.setattr(utils, 'time', clock)
    monkeypatch.setattr(cache_module, 'time', clock)

    state = SimpleNamespace(route='auth', authorized={'A': 'v1', 'B': 'v1'},
                            device_versions={}, anonymous='deny', events=[])

    def current():
        return OWNERS.get(current_browser_identity().user_id, '?')

    def body(owner, version):
        return f'{MARKERS[owner]} version={version}. ' + 'Private controlled article text. ' * 6

    class Auth:
        def __init__(self, owner=None):
            self.owner = owner
        def bind(self):
            owner = current()
            state.events.append(('auth_bind', owner))
            return Auth(owner)
        def match_source(self, url):
            assert url == URL
            state.events.append(('auth_lookup', self.owner))
            version = state.authorized.get(self.owner)
            if not version or state.route == 'reader':
                return None
            if state.route == 'browser':
                return {'domain': 'owner-scope.invalid', 'access_strategy': 'browser_first', 'cookies': []}
            return {'domain': 'owner-scope.invalid', 'access_strategy': 'cookies_replay',
                    'cookies': [{'name': 'synthetic', 'value': f'{self.owner}:{version}'}]}

    class Browser:
        def __init__(self, owner=None, device=''):
            self.owner = owner
            self.device = device
        def bind(self):
            binding = current_browser_identity()
            owner = OWNERS.get(binding.user_id, '?')
            state.events.append(('browser_bind', owner))
            return Browser(owner, binding.client_id)
        def is_connected(self):
            state.events.append(('browser_connected', self.owner))
            if current_browser_identity().refusal:
                return False
            return state.route == 'browser' and self.owner in state.authorized
        def fetch_url_outcome(self, url, *, max_chars=None, timeout=15):
            assert url == URL
            state.events.append(('browser_request', self.owner))
            version = state.device_versions.get(
                (self.owner, self.device), state.authorized[self.owner])
            return BrowserFetchResult('ok', body(self.owner, version), 200)

        def fetch_url(self, url, *, max_chars=None, timeout=15):
            result = self.fetch_url_outcome(url, max_chars=max_chars, timeout=timeout)
            return result.text if result.kind in ('ok', 'unknown') else None

    class Pool:
        def fetch_authenticated(self, url, *, cookies, proxy, timeout, max_chars):
            assert url == URL and proxy == '' and len(cookies) == 1
            owner, version = cookies[0]['value'].split(':')
            assert state.authorized.get(owner) == version
            state.events.append(('auth_request', owner))
            return body(owner, version)
        def fetch(self, *_args, **_kwargs):
            raise AssertionError('anonymous Playwright must not start')

    class Reader:
        name = 'synthetic-owner-reader'
        def read(self, url, *, max_chars=None, timeout=15):
            assert url == URL
            owner = current()
            state.events.append(('reader_request', owner))
            version = state.authorized.get(owner)
            return body(owner, version) if version else None

    def anonymous(url, *_args, **_kwargs):
        assert url == URL
        owner = current()
        state.events.append(('anonymous_request', owner))
        if state.anonymous == 'deny':
            raise HttpError(403, url)
        return SimpleNamespace(headers={'Content-Type': 'text/plain'}, encoding='utf-8'), (PUBLIC + '. ' + 'Public controlled article text. ' * 6).encode()

    monkeypatch.setattr(auth_source_scope, '_registered', ProviderBinding(Auth()))
    monkeypatch.setattr(browser_scope, '_registered', ProviderBinding(Browser()))
    monkeypatch.setattr(playwright_pool, '_pw_pool', Pool())
    monkeypatch.setattr(core, '_get_reader', lambda url: Reader() if state.route == 'reader' else None)
    monkeypatch.setattr(core, '_do_request', anonymous)
    monkeypatch.setattr(core, '_should_fetch', lambda *_args, **_kwargs: True)
    monkeypatch.setattr(core, '_is_known_spa', lambda _url: False)
    server = build_server()
    config = SearchConfig(fetch_max_chars_search=1000, fetch_url_deadline_secs=0,
                          skip_domains=set(), filter_enabled=False)

    def call(owner, entry='mcp', query='', device='', refusal=''):
        before_stats = cache.stats
        before_events = len(state.events)
        device = device or 'synthetic-device-' + owner
        binding = SearchBrowserBinding(IDS[owner], device, '', refusal)
        with binding.activate(), bind_call_config(config):
            if entry == 'mcp':
                args = {'url': URL, 'max_chars': 1000}
                if query:
                    args['query'] = query

                async def invoke():
                    return await server.call_tool('fetch_page', args)
                result = anyio.run(invoke)
                blocks = result.content if hasattr(result, 'content') else result[0] if isinstance(result, tuple) else result
                text = '\n'.join(getattr(block, 'text', '') or '' for block in blocks)
                reason = 'http_403' if 'http_403' in text else ('success' if not text.startswith('Could not read') else 'failure')
            elif entry == 'host':
                result = host_core._fetch_url_one(URL, '')
                text = result['page_content'] or ''
                reason = result['reason']
            else:
                raise AssertionError(entry)
        after_stats = cache.stats
        events = state.events[before_events:]
        counts = {name: sum(1 for e in events if e[0] == name) for name in (
            'auth_bind', 'auth_lookup', 'auth_request', 'browser_bind',
            'browser_connected', 'browser_request', 'reader_request', 'anonymous_request')}
        observation = {'entry': entry, 'owner': owner, 'device': device,
                       'refusal': refusal,
                       'cache_hits': after_stats['hits'] - before_stats['hits'],
                       'cache_misses': after_stats['misses'] - before_stats['misses'],
                       'cache_puts': after_stats['puts'] - before_stats['puts'],
                       **counts, 'events': events, 'reason': reason,
                       'A': MARKERS['A'] in text, 'B': MARKERS['B'] in text,
                       'public': PUBLIC in text, 'v1': 'version=v1' in text,
                       'v2': 'version=v2' in text}
        # Never emit fake cookies, much less real credentials, in observations.
        assert 'A:v1' not in text and 'B:v1' not in text
        print('OWNER_SCOPE_RECEIPT ' + json.dumps(observation, sort_keys=True), flush=True)
        return observation

    def search(owner):
        """One real orchestrator search-candidate fetch under *owner*."""
        from tofu_search.search import orchestrator
        from lib.search.browser_scope import SearchBrowserBinding
        from tofu_search.fetch import core as fetch_core
        query = 'OwnerScope synthetic private article'
        rows = [{'url': URL, 'title': query, 'snippet': query, 'source': 'Bing'}]
        monkeypatch.setattr(orchestrator, 'search_bing', lambda *_a, **_kw: rows)
        binding = SearchBrowserBinding(IDS[owner], 'synthetic-device-' + owner, '')
        before = fetch_core._fetch_cache.stats
        before_events = len(state.events)
        with binding.activate():
            results = orchestrator.perform_web_search(
                query, max_results=1, engines=['Bing'], fetch_pages=True,
                filter_pages=False, rerank=False, config=config)
        after = fetch_core._fetch_cache.stats
        events = state.events[before_events:]
        text = (results[0].get('full_content') or '') if results else ''
        observation = {'entry': 'search', 'owner': owner,
                       'cache_hits': after['hits'] - before['hits'],
                       'cache_misses': after['misses'] - before['misses'],
                       'auth_request': sum(1 for e in events if e[0] == 'auth_request'),
                       'browser_request': sum(1 for e in events if e[0] == 'browser_request'),
                       'reader_request': sum(1 for e in events if e[0] == 'reader_request'),
                       'anonymous_request': sum(1 for e in events if e[0] == 'anonymous_request'),
                       'A': MARKERS['A'] in text, 'B': MARKERS['B'] in text,
                       'public': PUBLIC in text}
        print('OWNER_SCOPE_RECEIPT ' + json.dumps(observation, sort_keys=True), flush=True)
        return observation

    yield state, call, search
    shutdown_bridge()


class _ScopedCache:
    """Test-only prototype: the existing cache plus an explicit provenance key."""

    def __init__(self, base, scope):
        self._base = base
        self._scope = scope

    def _key(self, key):
        return (self._scope(), key)

    def get(self, key, **kwargs):
        return self._base.get(self._key(key), **kwargs)

    def put(self, key, content, **kwargs):
        return self._base.put(self._key(key), content, **kwargs)

    @property
    def stats(self):
        return self._base.stats


def _install_scoped_cache(monkeypatch, state):
    """Install the test-only provenance-keyed wrapper around the real cache."""
    from lib.search.browser_scope import current_browser_identity
    from tofu_search.fetch import core as fetch_core
    from tofu_search.fetch import http as fetch_http

    def scope():
        binding = current_browser_identity()
        owner = OWNERS.get(binding.user_id, '?')
        return (owner, state.authorized.get(owner, ''),
                binding.client_id, binding.refusal)

    base = fetch_core._fetch_cache
    scoped = _ScopedCache(base, scope)
    monkeypatch.setattr(fetch_core, '_fetch_cache', scoped)
    monkeypatch.setattr(fetch_http, '_fetch_cache', scoped)
    return scoped
