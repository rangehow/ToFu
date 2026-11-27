"""Synthetic host-policy reentry probe for the real fetch cache.

Explicit-only; not a product test. A dataclass config subclass overrides
``__getattribute__`` so reading ``skip_domains`` is a synthetic host policy
callback that re-enters the real ``_FetchCache.get`` and ``put``. The cache and
HTTP path are real; the HTTP server is a verified self-built 127.0.0.1 loopback.

Run under the scratch env/guard with a bounded shell timeout:

    timeout 30s python3 tests/search/fetch_cache_lock_reentry_probe.py

If a cache lock were held while policy is read, the nested get would deadlock
and the process would time out. The probe also toggles the synthetic policy
from a second thread and records normal hit/miss results.
"""
from __future__ import annotations

import json
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from unittest.mock import patch

from tofu_search.config import SearchConfig, bind_call_config
from tofu_search.fetch import cache as cache_mod
from tofu_search.fetch import core, http, utils

HOST = '127.0.0.1'
PORT = 0
URL = f'http://{HOST}:{PORT}/public'
URL2 = f'http://{HOST}:{PORT}/public2'
BODY = ('LOCK_REENTRY_SYNTHETIC_' + 'x' * 100).encode()


class Handler(BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'
    counts = {}

    def log_message(self, *_args):
        pass

    def do_GET(self):
        path = self.path.split('?', 1)[0]
        self.counts[path] = self.counts.get(path, 0) + 1
        if path not in ('/public', '/public2'):
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header('Content-Type', 'text/plain; charset=utf-8')
        self.send_header('Cache-Control', 'public, max-age=60')
        self.send_header('Content-Length', str(len(BODY)))
        self.end_headers()
        self.wfile.write(BODY)


class ReentrantConfig(SearchConfig):
    def __init__(self, **kwargs):
        super().__init__(**kwargs)
        object.__setattr__(self, '_reentry', {
            'active': False, 'inside': False, 'events': [],
            'cache': None, 'url': URL,
        })

    def __getattribute__(self, name):
        if name == 'skip_domains':
            state = object.__getattribute__(self, '_reentry')
            if state['active'] and not state['inside']:
                state['inside'] = True
                state['events'].append('policy_read')
                try:
                    cache = state['cache']
                    cache.get(state['url'])
                    cache.put(state['url'], 'synthetic forged content')
                finally:
                    state['inside'] = False
            return super().__getattribute__('skip_domains')
        return super().__getattribute__(name)


def config(**overrides):
    values = dict(fetch_max_chars_search=1000, fetch_url_deadline_secs=0,
                  fetch_timeout=2, skip_domains=set(), filter_enabled=False,
                  block_private_addresses=False, proxy_url='',
                  proxy_dual_attempt=False)
    values.update(overrides)
    return SearchConfig(**values)


def read(cfg, cache, url=URL):
    with patch.object(core, '_fetch_cache', cache), \
            patch.object(http, '_fetch_cache', cache), \
            bind_call_config(cfg):
        diag = {}
        text = core.fetch_page_content(url, max_chars=1000, diag=diag)
    return text, diag


def main():
    global PORT, URL, URL2
    server = ThreadingHTTPServer((HOST, PORT), Handler)
    PORT = server.server_address[1]
    URL = f'http://{HOST}:{PORT}/public'
    URL2 = f'http://{HOST}:{PORT}/public2'
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    result = {'events': [], 'thread_errors': []}
    try:
        cache = utils._FetchCache(ttl=600, max_size=20, name='lock-reentry')
        normal = config()
        # Seed a real certified public entry.
        seed_text, _ = read(normal, cache, URL)
        result['seed'] = {'text': seed_text, 'cache_size': cache.size,
                          'sends': Handler.counts.get('/public', 0)}

        reentrant = ReentrantConfig(**normal.__dict__)
        object.__setattr__(reentrant, '_reentry', {
            'active': True, 'inside': False, 'events': [],
            'cache': cache, 'url': URL,
        })
        with bind_call_config(reentrant):
            hit_text = cache.get(URL)
        result['get_reentry'] = {
            'hit': hit_text is not None,
            'text': hit_text,
            'policy_reads': len(reentrant._reentry['events']),
            'cache_size': cache.size,
        }

        # Force an actual put admission: a different public URL.
        put_config = ReentrantConfig(**normal.__dict__)
        object.__setattr__(put_config, '_reentry', {
            'active': True, 'inside': False, 'events': [],
            'cache': cache, 'url': URL,
        })
        put_text, _ = read(put_config, cache, URL2)
        result['put_reentry'] = {
            'text': put_text,
            'policy_reads': len(put_config._reentry['events']),
            'cache_size': cache.size,
            'sends': Handler.counts.get('/public2', 0),
        }

        # Concurrent synthetic policy updates while reads proceed.
        stop = threading.Event()

        def update_loop():
            try:
                toggle = 0
                while not stop.is_set():
                    object.__setattr__(reentrant, 'skip_domains',
                                       {'other.invalid'} if toggle % 2 else set())
                    toggle += 1
                    time.sleep(0.001)
            except Exception as error:  # pragma: no cover - diagnostic
                result['thread_errors'].append(f'{type(error).__name__}: {error}')

        updater = threading.Thread(target=update_loop, daemon=True)
        updater.start()
        hits = misses = 0
        try:
            with bind_call_config(reentrant):
                for _ in range(100):
                    value = cache.get(URL)
                    if value is None:
                        misses += 1
                    else:
                        hits += 1
        finally:
            stop.set()
            updater.join(timeout=2)
        result['concurrent'] = {'hits': hits, 'misses': misses,
                                'thread_alive': updater.is_alive(),
                                'thread_errors': result['thread_errors']}
        result['cache_stats'] = cache.stats
        result['result'] = 'PASS'
    except Exception as error:
        result['result'] = 'FAIL'
        result['error'] = f'{type(error).__name__}: {error}'
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
    print('LOCK_REENTRY ' + json.dumps(result, sort_keys=True), flush=True)
    return 0 if result.get('result') == 'PASS' else 1


if __name__ == '__main__':
    raise SystemExit(main())
