"""Real anonymous-pool policy isolation through the host's owned worker binding.

Opt in with TOFU_SEARCH_TEST_BROWSER=1. Names and the server are loopback-only;
no user browser/device or registered browser provider is ever contacted.
"""

import os
import threading
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

from lib.search.browser_scope import SearchBrowserBinding, current_browser_identity
from lib.search.search_runtime import submit_search_worker
from tofu_search.config import SearchConfig, bind_call_config
from tofu_search.fetch.playwright_pool import PlaywrightPool, PlaywrightPolicyRefusal

pytestmark = [
    pytest.mark.visual,
    pytest.mark.skipif(os.environ.get('TOFU_SEARCH_TEST_BROWSER') != '1',
                       reason='opt-in isolated real Playwright runtime'),
]


@pytest.fixture(autouse=True)
def _restore_package_config():
    """Settings sync replaces the process-wide config; keep it test-local."""
    from tofu_search import config as config_module

    saved = config_module._global_config
    try:
        yield
    finally:
        config_module._global_config = saved


class OwnedLoopbackPool(PlaywrightPool):
    @staticmethod
    def _launch_args():
        return PlaywrightPool._launch_args() + [
            '--disable-background-networking',
            '--host-resolver-rules=MAP * 127.0.0.1',
            '--no-proxy-server',
        ]


@contextmanager
def owned_site():
    """One counting loopback site; every browser name resolves here."""
    requests = []
    request_lock = threading.Lock()

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_GET(self):
            with request_lock:
                requests.append(self.path)
            body = b'<main>Owned browser content for this isolated fixture.</main>'
            self.send_response(200)
            self.send_header('Content-Type', 'text/html')
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    thread = threading.Thread(target=server.serve_forever, kwargs={'poll_interval': .01})
    thread.start()

    def snapshot():
        with request_lock:
            return list(requests)

    try:
        yield f'http://allowed.localhost:{server.server_port}', snapshot
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


def set_deployment_bans(monkeypatch, bans):
    """Apply the exact same-process path a Settings save uses after persist.

    ``reload_config()`` updates ``lib.SKIP_DOMAINS`` then calls
    ``sync_search_config_if_loaded()``; this calls the bridge's public sync
    directly so the test does not rewrite the host's settings file.
    """
    import lib
    from lib.search.search_bridge import sync_search_config
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', set(bans))
    sync_search_config()


def test_deployment_ban_added_after_acceptance_stops_every_pending_owner(monkeypatch):
    with owned_site() as (origin, snapshot):
        pool = OwnedLoopbackPool()
        entered = threading.Event()
        release = threading.Event()
        first = SearchBrowserBinding('101', '', '', 'delegated_worker')
        second = SearchBrowserBinding('202', '', '', 'delegated_worker')

        def accepted_then_fetch(path):
            entered.set()
            assert release.wait(15)
            try:
                return pool.fetch(origin + path, timeout=8, max_chars=0)
            except PlaywrightPolicyRefusal as exc:
                return exc

        # Both tasks are accepted while the deployment list is empty. Their
        # captured SearchConfig snapshots therefore carry no bans.
        try:
            with ThreadPoolExecutor(max_workers=2) as workers:
                futures = []
                for owner, path in ((first, '/first'), (second, '/second')):
                    with owner.activate():
                        futures.append(submit_search_worker(workers, accepted_then_fetch, path))
                assert entered.wait(15)
                assert snapshot() == []
                # A Settings save applies the deployment ban to this process.
                set_deployment_bans(monkeypatch, {'allowed.localhost'})
                assert snapshot() == []
                release.set()
                results = [future.result(30) for future in futures]
            after = snapshot()
        finally:
            release.set()
            pool.shutdown()
    print(f'PENDING_AFTER_BAN results={[type(result).__name__ for result in results]} '
          f'requests={after}', flush=True)
    assert all(isinstance(result, PlaywrightPolicyRefusal) for result in results)
    assert all(result.reason == 'browser_policy_unenforceable' for result in results)
    assert after == []
    # The new ban was seen before any browser resource was acquired.
    assert pool._runtime is None


def test_deployment_policy_governs_new_calls_in_both_directions(monkeypatch):
    with owned_site() as (origin, snapshot):
        pool = OwnedLoopbackPool()
        owner = SearchBrowserBinding('303', '', '', 'delegated_worker')

        def fetch(path):
            with owner.activate():
                try:
                    return pool.fetch(origin + path, timeout=8, max_chars=0)
                except PlaywrightPolicyRefusal as exc:
                    return exc

        try:
            set_deployment_bans(monkeypatch, {'allowed.localhost'})
            assert isinstance(fetch('/banned'), PlaywrightPolicyRefusal)
            assert snapshot() == []
            # Unblock restores ordinary browser use for NEW calls.
            set_deployment_bans(monkeypatch, set())
            allowed = fetch('/unblocked')
            assert allowed and 'Owned browser content' in allowed
            assert snapshot() == ['/unblocked']
            # Re-blocking applies to the next call without a restart.
            set_deployment_bans(monkeypatch, {'allowed.localhost'})
            assert isinstance(fetch('/blocked-again'), PlaywrightPolicyRefusal)
            assert snapshot() == ['/unblocked']
            set_deployment_bans(monkeypatch, set())
            assert fetch('/unblocked-again')
            assert snapshot() == ['/unblocked', '/unblocked-again']
        finally:
            pool.shutdown()
        assert not pool._runtime._thread.is_alive()
        print(f'DEPLOYMENT_POLICY snapshot={snapshot()}', flush=True)


def test_same_and_different_principals_keep_call_policies_isolated():
    requests = []
    request_lock = threading.Lock()

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass
        def do_GET(self):
            with request_lock:
                requests.append(self.path)
            body = b'<main>Owned browser content for this isolated fixture.</main>'
            self.send_response(200)
            self.send_header('Content-Type', 'text/html')
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    thread = threading.Thread(target=server.serve_forever, kwargs={'poll_interval': .01})
    thread.start()
    pool = OwnedLoopbackPool()
    barrier = threading.Barrier(5)
    first = SearchBrowserBinding('101', '', '', 'delegated_worker')
    second = SearchBrowserBinding('202', '', '', 'delegated_worker')
    third = SearchBrowserBinding('303', '', '', 'delegated_worker')
    calls = [
        (first, 'first-banned', {'blocked.localhost'}),
        (first, 'first-allowed', set()),
        (second, 'second-banned', {'other.example.test'}),
        (third, 'third-allowed', set()),
    ]
    def execute(path):
        identity = current_browser_identity()
        barrier.wait(15)
        try:
            result = pool.fetch(f'http://allowed.localhost:{server.server_port}/{path}',
                                timeout=8, max_chars=0)
        except PlaywrightPolicyRefusal as exc:
            result = exc
        return identity, result

    try:
        with ThreadPoolExecutor(max_workers=4) as workers:
            futures = []
            for identity, path, bans in calls:
                config = SearchConfig(skip_domains=bans, browser_proxy_resolver=lambda _url: {})
                with identity.activate(), bind_call_config(config):
                    futures.append(submit_search_worker(workers, execute, path))
            barrier.wait(15)
            results = [future.result(30) for future in futures]
        with request_lock:
            before_shutdown = list(requests)
    finally:
        pool.shutdown()
        server.shutdown()
        server.server_close()
        thread.join()
    with request_lock:
        after_shutdown = list(requests)
    print(f'HOST_OWNERS before_shutdown={before_shutdown} after_shutdown={after_shutdown}', flush=True)
    assert [row[0] for row in results] == [row[0] for row in calls]
    assert isinstance(results[0][1], PlaywrightPolicyRefusal)
    assert isinstance(results[2][1], PlaywrightPolicyRefusal)
    assert all(results[index][1] and 'Owned browser content' in results[index][1]
               for index in (1, 3))
    assert Counter(before_shutdown) == Counter({'/first-allowed': 1, '/third-allowed': 1})
    assert after_shutdown == before_shutdown
    assert not thread.is_alive()
    assert pool._runtime.snapshot() == {'active_calls': 0, 'owner_threads': 0}
