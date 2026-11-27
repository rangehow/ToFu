"""Real anonymous-pool policy isolation through the host's owned worker binding.

Opt in with TOFU_SEARCH_TEST_BROWSER=1. Names and the server are loopback-only;
no user browser/device or registered browser provider is ever contacted.
"""

import os
import threading
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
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


class OwnedLoopbackPool(PlaywrightPool):
    @staticmethod
    def _launch_args():
        return PlaywrightPool._launch_args() + [
            '--disable-background-networking',
            '--host-resolver-rules=MAP * 127.0.0.1',
            '--no-proxy-server',
        ]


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
