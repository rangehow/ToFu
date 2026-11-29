"""Compare HTTP freshness admission between the 99d parent and current cache.

Explicit-only; not auto-collected. A self-built 127.0.0.1 server serves one
synthetic public body with controlled Date/Age/Last-Modified/Vary/no-cache
headers. The probe uses the real core -> requests -> cache path and records
whether the second call reuses the entry. It does not decide product policy;
it prints the observed baseline/candidate behavior for an owner decision.
"""
from __future__ import annotations

import json
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from unittest.mock import patch
from urllib.parse import urlsplit

from tofu_search.config import SearchConfig, bind_call_config
from tofu_search.fetch import core, http, utils

HOST = '127.0.0.1'
PORT = 0
BODY = ('FRESHNESS_SYNTHETIC_' + 'x' * 120).encode()


class Handler(BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'
    counts = {}
    lock = threading.Lock()

    def log_message(self, *_args):
        pass

    def do_GET(self):
        path = urlsplit(self.path).path
        with self.lock:
            self.counts[path] = self.counts.get(path, 0) + 1
        headers = {'Content-Type': 'text/plain; charset=utf-8'}
        if path == '/public':
            headers['Cache-Control'] = 'public'
        elif path == '/public-age':
            headers.update({'Cache-Control': 'public', 'Age': '9999'})
        elif path == '/public-date':
            headers.update({'Cache-Control': 'public',
                            'Date': time.strftime('%a, %d %b %Y %H:%M:%S GMT',
                                                  time.gmtime(time.time() - 9999))})
        elif path == '/public-last-modified':
            headers.update({'Cache-Control': 'public',
                            'Last-Modified': 'Wed, 01 Jan 2020 00:00:00 GMT'})
        elif path == '/public-date-max-age':
            headers.update({'Cache-Control': 'public, max-age=60',
                            'Date': time.strftime('%a, %d %b %Y %H:%M:%S GMT',
                                                  time.gmtime(time.time() - 9999))})
        elif path == '/public-last-modified-max-age':
            headers.update({'Cache-Control': 'public, max-age=60',
                            'Last-Modified': 'Wed, 01 Jan 2020 00:00:00 GMT'})
        elif path == '/public-vary':
            headers.update({'Cache-Control': 'public', 'Vary': 'Accept'})
        elif path == '/public-no-cache':
            headers['Cache-Control'] = 'public, no-cache'
        elif path == '/public-max-age-zero':
            headers['Cache-Control'] = 'public, max-age=0'
        elif path == '/public-max-age-age':
            headers.update({'Cache-Control': 'public, max-age=60', 'Age': '61'})
        elif path == '/private':
            headers['Cache-Control'] = 'private'
        else:
            self.send_error(404)
            return
        headers['Content-Length'] = str(len(BODY))
        self.send_response(200)
        for name, value in headers.items():
            self.send_header(name.replace('_', '-'), value)
        self.end_headers()
        self.wfile.write(BODY)


def read(path, cache, cfg):
    before = cache.stats
    key = urlsplit(path).path
    before_sends = Handler.counts.get(key, 0)
    diag = {}
    with patch.object(core, '_fetch_cache', cache), \
            patch.object(http, '_fetch_cache', cache), \
            bind_call_config(cfg):
        text = core.fetch_page_content(f'http://{HOST}:{PORT}{path}',
                                       max_chars=1000, diag=diag)
    after = cache.stats
    return {'text': text, 'diag': diag,
            'hits': after['hits'] - before['hits'],
            'puts': after['puts'] - before['puts'],
            'size': after['size'],
            'sends': Handler.counts.get(key, 0) - before_sends}


def main():
    global PORT
    server = ThreadingHTTPServer((HOST, PORT), Handler)
    PORT = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    cases = ['/public', '/public-age', '/public-date', '/public-last-modified',
             '/public-date-max-age', '/public-last-modified-max-age',
             '/public-vary', '/public-no-cache', '/public-max-age-zero',
             '/public-max-age-age', '/private']
    results = []
    try:
        for path in cases:
            cache = utils._FetchCache(ttl=600, max_size=20, name='freshness')
            cfg = SearchConfig(fetch_max_chars_search=1000,
                               fetch_url_deadline_secs=0, fetch_timeout=2,
                               skip_domains=set(), filter_enabled=False,
                               block_private_addresses=False, proxy_url='',
                               proxy_dual_attempt=False)
            first = read(path, cache, cfg)
            second = read(path, cache, cfg)
            results.append({'path': path, 'first': first, 'second': second,
                            'cache_size': cache.size})
            print('FRESHNESS_PROBE ' + json.dumps(results[-1], sort_keys=True),
                  flush=True)
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
    print(json.dumps({'results': results}, indent=2))
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
