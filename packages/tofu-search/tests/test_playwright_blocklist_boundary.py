"""Owned Chromium proof for browser source-ban admission and cleanup.

The browser resolves every hostname to loopback; the only HTTP server is this
fixture. Run browser tests with TOFU_SEARCH_TEST_BROWSER=1. No user browser,
external site, credentials, proxy, or preexisting browser state is used.
"""

import asyncio
import json
import os
import threading
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from types import SimpleNamespace

import pytest

from tofu_search.config import SearchConfig, bind_call_config
from tofu_search.fetch.playwright_pool import PlaywrightPool, PlaywrightPolicyRefusal


REAL_BROWSER = pytest.mark.skipif(
    os.environ.get('TOFU_SEARCH_TEST_BROWSER') != '1',
    reason='opt-in real Playwright runtime',
)


class IsolatedPool(PlaywrightPool):
    """A fresh owned browser whose name resolution cannot reach the Internet."""

    @staticmethod
    def _launch_args():
        return PlaywrightPool._launch_args() + [
            '--disable-background-networking',
            '--host-resolver-rules=MAP * 127.0.0.1',
            '--no-proxy-server',
        ]


@contextmanager
def owned_sites():
    requests = []
    lock = threading.Lock()
    control = SimpleNamespace(gate_entered=threading.Event(), gate_release=threading.Event(),
                              gate_done=threading.Event())

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_GET(self):
            host = self.headers.get('Host', '').split(':', 1)[0]
            with lock:
                requests.append((host, self.path))
            blocked = f'http://blocked.localhost:{self.server.server_port}'
            if self.path in ('/redirect', '/relative'):
                self.send_response(302)
                self.send_header('Location', blocked + '/redirect-target'
                                 if self.path == '/redirect' else '/relative-target')
                self.send_header('Content-Length', '0')
                self.end_headers()
                return
            if self.path == '/gate':
                control.gate_entered.set()
                try:
                    if control.gate_release.wait(15):
                        self.send_response(200)
                        self.send_header('Content-Length', '0')
                        self.end_headers()
                except (BrokenPipeError, ConnectionResetError):
                    pass
                finally:
                    control.gate_done.set()
                return
            if self.path == '/hold':
                body = ('<main></main><script>fetch("/gate").then(() => '
                        'fetch("/after-cancel"));</script>')
            elif self.path == '/hold-worker':
                body = ('<main></main><script>'
                        'navigator.serviceWorker.register("/sw-hold.js");</script>')
            elif self.path == '/sw-hold.js':
                body = ('self.addEventListener("install", event => event.waitUntil('
                        'fetch("/gate").then(() => fetch("/after-cancel"))));')
            elif self.path == '/resources':
                body = ('<main>Waiting for owned resources</main>'
                        '<iframe src="' + blocked + '/frame"></iframe>'
                        '<script>fetch(' + json.dumps(blocked + '/xhr')
                        + ', {mode:"no-cors"}).then(() => '
                        'document.querySelector("main").textContent = '
                        '"Owned resources completed for the archive fixture.");</script>')
            elif self.path == '/worker':
                body = ('<main>Waiting for owned service worker</main><script>'
                        'navigator.serviceWorker.register("/sw.js")'
                        '.then(() => navigator.serviceWorker.ready)'
                        '.then(() => document.querySelector("main").textContent = '
                        '"Owned service worker completed for the archive fixture.")'
                        '.catch(e => document.querySelector("main").textContent = '
                        '"Worker failed: " + e);</script>')
            elif self.path == '/sw.js':
                body = ('self.addEventListener("install", event => event.waitUntil('
                        'fetch(' + json.dumps(blocked + '/worker-outbound')
                        + ', {mode:"no-cors"}).then(() => self.skipWaiting())));'
                        'self.addEventListener("activate", event => '
                        'event.waitUntil(self.clients.claim()));')
            else:
                body = '<main>Owned archive response with readable fixture content.</main>'
            body = body.encode()
            self.send_response(200)
            self.send_header('Content-Type', 'application/javascript' if self.path.endswith('.js')
                             else 'text/html; charset=utf-8')
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            try:
                self.wfile.write(body)
            except (BrokenPipeError, ConnectionResetError):
                pass

    server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    thread = threading.Thread(target=server.serve_forever, kwargs={'poll_interval': .01})
    thread.start()
    def snapshot():
        with lock:
            return list(requests)
    try:
        yield f'http://allowed.localhost:{server.server_port}', server.server_port, snapshot, control
    finally:
        control.gate_release.set()
        server.shutdown()
        server.server_close()
        thread.join()


def config_with(*bans):
    return SearchConfig(skip_domains=set(bans), block_private_addresses=False,
                        browser_proxy_resolver=lambda _url: {})


@REAL_BROWSER
@pytest.mark.parametrize('scenario', ['redirect', 'relative', 'resources', 'worker'])
def test_nonempty_ban_prevents_all_anonymous_browser_traffic(scenario):
    with owned_sites() as (origin, port, snapshot, _control):
        pool = IsolatedPool()
        error = None
        try:
            rule = (origin + '/relative-target' if scenario == 'relative'
                    else f'blocked.localhost:{port}')
            with bind_call_config(config_with(rule)):
                try:
                    pool.fetch(origin + '/' + scenario, timeout=5, max_chars=0)
                except RuntimeError as exc:
                    error = exc
            after_call = snapshot()
        finally:
            pool.shutdown()
        after_shutdown = snapshot()
        print(f'BAN scenario={scenario} after_call={after_call} after_shutdown={after_shutdown}', flush=True)
        assert after_call == []
        assert after_shutdown == []
        assert isinstance(error, PlaywrightPolicyRefusal)
        assert error.reason == 'browser_policy_unenforceable'
        assert 'skip_domains' in str(error)


@REAL_BROWSER
@pytest.mark.parametrize('scenario, expected', [
    ('redirect', '/redirect-target'),
    ('relative', '/relative-target'),
    ('resources', '/xhr'),
    ('worker', '/worker-outbound'),
])
def test_unbanned_owned_chromium_fixture_and_extraction(scenario, expected):
    with owned_sites() as (origin, _port, snapshot, _control):
        pool = IsolatedPool()
        try:
            with bind_call_config(config_with()):
                text = pool.fetch(origin + '/' + scenario, timeout=8, max_chars=0)
            after_call = snapshot()
        finally:
            pool.shutdown()
        after_shutdown = snapshot()
        counts = Counter(path for _host, path in after_call)
        print(f'NO_BAN scenario={scenario} counts={dict(counts)} after_shutdown={after_shutdown}', flush=True)
        assert text and 'archive' in text.lower()
        destination_host = 'allowed.localhost' if scenario == 'relative' else 'blocked.localhost'
        assert (destination_host, expected) in after_call
        if scenario == 'resources':
            assert ('blocked.localhost', '/frame') in after_call
        assert after_shutdown == after_call


@pytest.mark.unit
@pytest.mark.parametrize('entry', [
    'example.test', 'example.test:443/private', '*/**/secret',
    'EXAMPLE.TEST./PRIVATE', 'bücher.example/straße',
    'xn--bcher-kva.example/stra%C3%9Fe', '*',
])
@pytest.mark.parametrize('mode', ['fetch', 'submit_fetch', 'auth_fetch', 'auth_search',
                                  'submit_auth_fetch', 'submit_auth_search',
                                  'direct_fetch', 'direct_auth_fetch', 'direct_auth_search'])
def test_nonempty_call_policy_refuses_before_browser_acquisition(entry, mode, monkeypatch):
    import tofu_search.fetch.playwright_pool as module

    monkeypatch.setattr(module, 'HAS_PLAYWRIGHT', True)
    pool = PlaywrightPool()
    monkeypatch.setattr(pool, '_get_runtime', lambda: pytest.fail('browser runtime was acquired'))
    url = 'https://allowed.example.test/page'
    with bind_call_config(config_with(entry)), pytest.raises(PlaywrightPolicyRefusal,
                                                             match='search.skip_domains') as refusal:
        if mode == 'fetch':
            pool.fetch(url)
        elif mode == 'submit_fetch':
            pool.submit_task('fetch', (url, 5, 0))
        elif mode == 'auth_fetch':
            pool.fetch_authenticated(url, cookies=[])
        elif mode == 'auth_search':
            pool.search_authenticated(url, cookies=[])
        elif mode == 'submit_auth_fetch':
            pool.submit_task('auth_fetch', {'url': url})
        elif mode == 'submit_auth_search':
            pool.submit_task('auth_search', {'url': url})
        elif mode == 'direct_fetch':
            asyncio.run(pool._do_fetch(None, url, 5, 0))
        elif mode == 'direct_auth_fetch':
            asyncio.run(pool._do_fetch_authenticated(None, {'url': url}))
        else:
            asyncio.run(pool._do_search_authenticated(None, {'url': url}))
    assert pool._runtime is None
    assert refusal.value.reason == 'browser_policy_unenforceable'


@pytest.mark.unit
def test_current_process_ban_refuses_even_when_call_snapshot_was_empty(monkeypatch):
    import tofu_search.fetch.playwright_pool as module
    from tofu_search import configure

    monkeypatch.setattr(module, 'HAS_PLAYWRIGHT', True)
    pool = PlaywrightPool()
    monkeypatch.setattr(pool, '_get_runtime',
                        lambda: pytest.fail('browser runtime was acquired'))
    # The call-bound snapshot is empty; the deployment-wide setting gained a
    # ban after the call was accepted.
    configure(skip_domains={'late.example.test'})
    with bind_call_config(config_with()), pytest.raises(PlaywrightPolicyRefusal) as refusal:
        pool.fetch('https://allowed.example.test/page')
    assert refusal.value.reason == 'browser_policy_unenforceable'
    assert pool._runtime is None


@pytest.mark.unit
def test_unreadable_current_process_policy_fails_closed(monkeypatch):
    import tofu_search.config as config_module
    import tofu_search.fetch.playwright_pool as module

    monkeypatch.setattr(module, 'HAS_PLAYWRIGHT', True)
    pool = PlaywrightPool()
    monkeypatch.setattr(pool, '_get_runtime',
                        lambda: pytest.fail('browser runtime was acquired'))

    class UnreadablePolicy:
        @property
        def skip_domains(self):
            raise OSError('settings mirror unavailable')

    monkeypatch.setattr(config_module, '_global_config', UnreadablePolicy())
    with bind_call_config(config_with()), pytest.raises(PlaywrightPolicyRefusal,
                                                        match='could not be read'):
        pool.fetch('https://allowed.example.test/page')
    assert pool._runtime is None


@pytest.mark.unit
def test_another_calls_ban_does_not_override_this_call(monkeypatch):
    import contextvars
    from tofu_search.config import get_config

    pool = PlaywrightPool()
    submitted = []

    class Runtime:
        def submit(self, _action, *, needs_resource=True):
            submitted.append(contextvars.copy_context())
            return object()

    monkeypatch.setattr(pool, '_get_runtime', lambda: Runtime())
    with bind_call_config(config_with('other-owner.example.test')):
        with pytest.raises(PlaywrightPolicyRefusal):
            pool.submit_task('fetch', ('https://allowed.example.test', 5, 0))
    with bind_call_config(config_with()):
        pool.submit_task('fetch', ('https://allowed.example.test', 5, 0))
    assert len(submitted) == 1
    assert submitted[0].run(get_config).skip_domains == set()


@pytest.mark.unit
def test_call_binding_snapshots_policy_and_gates_custom_kinds(monkeypatch):
    import contextvars
    from tofu_search.config import get_config

    pool = PlaywrightPool()
    submitted = []
    class Runtime:
        def submit(self, _action, *, needs_resource=True):
            submitted.append(contextvars.copy_context())
            return object()
    monkeypatch.setattr(pool, '_get_runtime', lambda: Runtime())
    config = config_with()
    with bind_call_config(config):
        pool.submit_task('fetch', ('https://allowed.example.test', 5, 0))
        config.skip_domains.add('late-change.example.test')
    assert submitted[0].run(get_config).skip_domains == set()
    # pdf_render is self-contained and aborts every request, so it remains
    # available under a ban. A custom kind is default-deny: without an explicit
    # policy_guard it cannot start while the bound policy is nonempty.
    with bind_call_config(config):
        pool.submit_task('pdf_render', {'html': '<p>self-contained</p>'})
        with pytest.raises(PlaywrightPolicyRefusal):
            pool.submit_task('registered_custom', {})
    assert len(submitted) == 2
    with bind_call_config(config_with()):
        pool.submit_task('registered_custom', {})
    assert len(submitted) == 3


@pytest.mark.unit
def test_policy_failure_is_not_swallowed_by_wait():
    class RefusedCall:
        def result(self, _timeout):
            raise PlaywrightPolicyRefusal('search.skip_domains')
    with pytest.raises(PlaywrightPolicyRefusal, match='skip_domains'):
        PlaywrightPool()._wait_call(RefusedCall(), 5)


@REAL_BROWSER
def test_concurrent_owners_keep_bans_call_local_on_shared_browser():
    with owned_sites() as (origin, port, snapshot, _control):
        pool = IsolatedPool()
        barrier = threading.Barrier(5)
        def attempt(path, ban):
            with bind_call_config(config_with(*([ban] if ban else []))):
                barrier.wait(10)
                try:
                    return pool.fetch(origin + path, timeout=8, max_chars=0)
                except PlaywrightPolicyRefusal as exc:
                    return exc
        try:
            with ThreadPoolExecutor(max_workers=4) as executor:
                # The first two calls share the same policy/owner; the third
                # models a distinct owner's ban, the fourth has no ban.
                first = executor.submit(attempt, '/redirect', f'blocked.localhost:{port}')
                second = executor.submit(attempt, '/resources', f'blocked.localhost:{port}')
                other = executor.submit(attempt, '/worker', 'another-owner.example.test')
                allowed = executor.submit(attempt, '/plain', '')
                barrier.wait(10)
                results = [call.result(20) for call in (first, second, other, allowed)]
            after_call = snapshot()
        finally:
            pool.shutdown()
        after_shutdown = snapshot()
        print(f'OWNER_CONCURRENCY after_call={after_call} after_shutdown={after_shutdown}', flush=True)
        assert all(isinstance(result, PlaywrightPolicyRefusal) for result in results[:3])
        assert results[3] and 'archive' in results[3].lower()
        assert after_call == [('allowed.localhost', '/plain')]
        assert after_shutdown == after_call
        assert pool._runtime.snapshot() == {'active_calls': 0, 'owner_threads': 0}


@REAL_BROWSER
@pytest.mark.parametrize('path', ['/hold', '/hold-worker'])
def test_cancel_joins_context_before_pending_page_can_continue_network(path):
    with owned_sites() as (origin, _port, snapshot, control):
        pool = IsolatedPool()
        try:
            with bind_call_config(config_with()):
                call = pool.submit_task('fetch', (origin + path, 20, 0))
            assert control.gate_entered.wait(15), snapshot()
            call.cancel_and_join()
            assert call.done()
            after_cancel = snapshot()
            control.gate_release.set()
            assert control.gate_done.wait(15)
            pool.shutdown()
            after_shutdown = snapshot()
        finally:
            control.gate_release.set()
            pool.shutdown()
        print(f'CANCEL path={path} after_cancel={after_cancel} after_shutdown={after_shutdown}', flush=True)
        assert ('allowed.localhost', '/gate') in after_cancel
        assert ('allowed.localhost', '/after-cancel') not in after_shutdown
        assert after_shutdown == after_cancel
        assert pool._runtime.snapshot() == {'active_calls': 0, 'owner_threads': 0}


@pytest.mark.unit
def test_unrelated_ban_keeps_safe_direct_http_available(monkeypatch):
    from tofu_search.fetch.core import fetch_page_content

    monkeypatch.setenv('NO_PROXY', '*')
    monkeypatch.setenv('no_proxy', '*')
    with owned_sites() as (_origin, port, snapshot, _control):
        cfg = config_with(f'blocked.localhost:{port}')
        cfg.proxy_dual_attempt = False
        diag = {}
        with bind_call_config(cfg):
            text = fetch_page_content(f'http://127.0.0.1:{port}/plain', max_chars=0, diag=diag)
        assert text and 'archive response' in text.lower()
        assert snapshot() == [('127.0.0.1', '/plain')]
        assert diag.get('reason') not in ('skip_domain', 'browser_policy_unenforceable')
