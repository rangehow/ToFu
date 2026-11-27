"""Self-built loopback probe for real requests → core → cache entry.

Explicit-only; not a product test. A local ThreadingHTTPServer on 127.0.0.1
serves synthetic bytes. No external DNS/network is used; the audit guard allows
only loopback. The probe records actual HTTP sends, decoded body/error contract,
cache hits and entries for Content-Length, gzip, chunked and close-delimited
responses.
"""
from __future__ import annotations

import gzip
import json
import socket
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from unittest.mock import patch

from tofu_search.config import SearchConfig, bind_call_config
from tofu_search.fetch import core, http, utils

HOST = '127.0.0.1'
PORT = 0
PUBLIC = b'LOOPBACK_PUBLIC_' + b'x' * 100
GZIP_PUBLIC = b'LOOPBACK_GZIP_' + b'g' * 100
CHUNK_A = b'LOOPBACK_CHUNK_A_' + b'a' * 100
CHUNK_B = b'LOOPBACK_CHUNK_B_' + b'b' * 100


def chunked(chunks, *, terminator=True):
    out = bytearray()
    for chunk in chunks:
        out += f'{len(chunk):x}\r\n'.encode() + chunk + b'\r\n'
    if terminator:
        out += b'0\r\n\r\n'
    return bytes(out)


class Handler(BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'
    counts = {}
    lock = threading.Lock()

    def log_message(self, *_args):
        pass

    def _count(self, key):
        with self.lock:
            self.counts[key] = self.counts.get(key, 0) + 1
            return self.counts[key]

    def do_GET(self):
        path = self.path.split('?', 1)[0]
        self._count(path)
        if path == '/redirect':
            self.send_response(302)
            self.send_header('Location', '/public')
            self.send_header('Content-Length', '0')
            self.end_headers()
            return
        if path == '/public':
            self._plain(PUBLIC, 'public')
            return
        if path == '/query':
            self._plain(PUBLIC, 'public')
            return
        if path == '/private':
            self._plain(PUBLIC, 'private')
            return
        if path == '/short':
            self._short(PUBLIC, len(PUBLIC) - 10)
            return
        if path == '/long':
            self._short(PUBLIC, len(PUBLIC) + 10)
            return
        if path == '/gzip':
            compressed = gzip.compress(GZIP_PUBLIC)
            self.send_response(200)
            self.send_header('Content-Type', 'text/plain; charset=utf-8')
            self.send_header('Cache-Control', 'public, max-age=60')
            self.send_header('Content-Encoding', 'gzip')
            self.send_header('Content-Length', str(len(compressed)))
            self.end_headers()
            self.wfile.write(compressed)
            return
        if path == '/gzip-truncated':
            compressed = gzip.compress(GZIP_PUBLIC)[:-8]
            self.send_response(200)
            self.send_header('Content-Type', 'text/plain; charset=utf-8')
            self.send_header('Cache-Control', 'public, max-age=60')
            self.send_header('Content-Encoding', 'gzip')
            self.send_header('Content-Length', str(len(compressed)))
            self.end_headers()
            self.wfile.write(compressed)
            return
        if path == '/chunked':
            self._chunked(chunked([CHUNK_A, CHUNK_B]))
            return
        if path == '/chunked-truncated':
            self._chunked(chunked([CHUNK_A], terminator=False))
            return
        if path == '/close':
            body = b'LOOPBACK_CLOSE_' + b'c' * 100
            self.protocol_version = 'HTTP/1.0'
            self.send_response(200)
            self.send_header('Content-Type', 'text/plain; charset=utf-8')
            self.send_header('Cache-Control', 'public, max-age=60')
            self.send_header('Connection', 'close')
            self.end_headers()
            self.wfile.write(body)
            self.close_connection = True
            return
        if path == '/multi-encoding':
            self.send_response(200)
            self.send_header('Content-Type', 'text/plain; charset=utf-8')
            self.send_header('Cache-Control', 'public, max-age=60')
            self.send_header('Content-Encoding', 'gzip, gzip')
            self.send_header('Content-Length', str(len(PUBLIC)))
            self.end_headers()
            self.wfile.write(PUBLIC)
            return
        self.send_error(404)

    def _plain(self, body, cache_control):
        self.send_response(200)
        self.send_header('Content-Type', 'text/plain; charset=utf-8')
        self.send_header('Cache-Control', f'{cache_control}, max-age=60')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _short(self, body, declared):
        self.send_response(200)
        self.send_header('Content-Type', 'text/plain; charset=utf-8')
        self.send_header('Cache-Control', 'public, max-age=60')
        self.send_header('Content-Length', str(declared))
        self.end_headers()
        self.wfile.write(body)

    def _chunked(self, body):
        self.send_response(200)
        self.send_header('Content-Type', 'text/plain; charset=utf-8')
        self.send_header('Cache-Control', 'public, max-age=60')
        self.send_header('Transfer-Encoding', 'chunked')
        self.end_headers()
        self.wfile.write(body)
        self.wfile.flush()


def read(path, cache, cfg, *, max_chars=1000):
    before = cache.stats
    count_key = path.split('?', 1)[0]
    before_sends = Handler.counts.get(count_key, 0)
    diag = {}
    with patch.object(core, '_fetch_cache', cache), \
            patch.object(http, '_fetch_cache', cache), \
            bind_call_config(cfg):
        text = core.fetch_page_content(
            f'http://{HOST}:{PORT}{path}', max_chars=max_chars, diag=diag)
    after = cache.stats
    return {'text': text, 'diag': diag,
            'hits': after['hits'] - before['hits'],
            'puts': after['puts'] - before['puts'],
            'size': after['size'],
            'sends': Handler.counts.get(count_key, 0) - before_sends}


def case(name, path, *, expected_hit, max_chars=1000, text_marker=None,
         expect_none=False):
    cache = utils._FetchCache(ttl=600, max_size=20, name='loopback')
    cfg = SearchConfig(fetch_max_chars_search=1000, fetch_url_deadline_secs=0,
                       fetch_timeout=2,
                       skip_domains=set(), filter_enabled=False,
                       block_private_addresses=False, proxy_url='',
                       proxy_dual_attempt=False)
    first = read(path, cache, cfg, max_chars=max_chars)
    second = read(path, cache, cfg, max_chars=max_chars)
    if expect_none:
        assert first['text'] is None and second['text'] is None, (name, first, second)
    elif text_marker is not None:
        assert first['text'] and text_marker in first['text'], (name, first)
        assert second['text'] and text_marker in second['text'], (name, second)
    if expected_hit:
        assert second['hits'] == 1 and second['sends'] == 0, (name, first, second)
    else:
        assert second['hits'] == 0 and second['sends'] >= 1, (name, first, second)
    return {'scenario': name, 'first': first, 'second': second,
            'cache_size': cache.size, 'expected_hit': expected_hit,
            'result': 'PASS'}


def main():
    global PORT
    server = ThreadingHTTPServer((HOST, PORT), Handler)
    PORT = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    results = []
    cases = [
        ('public', '/public', True, PUBLIC.decode()),
        ('public-zero-limit', '/public', False, PUBLIC.decode()),
        ('private', '/private', False, PUBLIC.decode()),
        ('query', '/query?page=2', False, PUBLIC.decode()),
        ('header-short', '/short', True, 'LOOPBACK_PUBLIC_'),
        ('header-long', '/long', False, None),
        ('gzip-public', '/gzip', True, GZIP_PUBLIC.decode()),
        ('gzip-truncated', '/gzip-truncated', False, None),
        ('chunked-complete', '/chunked', False, CHUNK_A.decode()),
        ('chunked-truncated', '/chunked-truncated', False, None),
        ('close-delimited', '/close', False, b'LOOPBACK_CLOSE_'.decode()),
        ('multiple-encoding', '/multi-encoding', False, None),
        ('redirect-public', '/redirect', True, PUBLIC.decode()),
    ]
    try:
        for name, path, expected, marker in cases:
            try:
                result = case(name, path, expected_hit=expected,
                              max_chars=0 if name == 'public-zero-limit' else 1000,
                              text_marker=marker)
            except Exception as error:
                result = {'scenario': name, 'result': 'FAIL',
                          'error': f'{type(error).__name__}: {error}'}
            results.append(result)
            print('LOOPBACK_CACHE ' + json.dumps(result, sort_keys=True), flush=True)
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
    print(json.dumps({'results': results,
                      'pass': sum(r['result'] == 'PASS' for r in results),
                      'fail': sum(r['result'] == 'FAIL' for r in results)},
                     indent=2))
    return 0 if all(r['result'] == 'PASS' for r in results) else 1


if __name__ == '__main__':
    raise SystemExit(main())
