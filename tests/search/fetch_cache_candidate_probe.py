"""Independent probe for the fixed fetch-cache candidate.

Explicit-only: this file is not named ``test_*.py`` and is not a product test.
It runs against a fixed candidate tree with a controlled HTTP adapter, fake
reader/browser/auth providers and synthetic owners. No real network, browser,
credential or user data is used.

Run against the candidate export/checkout:

    PYTHONPATH="$PWD:$PWD/packages/tofu-search" python3 \
      tests/search/fetch_cache_candidate_probe.py

The probe records provider sends, cache hits/misses/puts, visible markers and
diagnostics. It asserts the candidate's declared fail-closed behavior and marks
observations that the controlled harness cannot prove.
"""
from __future__ import annotations

import gzip
import io
import json
import socket
import threading
import time
from contextlib import ExitStack, contextmanager
from types import SimpleNamespace
from unittest.mock import patch

from requests import Response
from requests.adapters import HTTPAdapter
from requests.structures import CaseInsensitiveDict
from urllib3.response import HTTPResponse

from tofu_search.fetch import cache as cache_mod
from tofu_search.fetch import core, utils
from tofu_search.fetch.http import BrowserFetchResult, HttpError
from tofu_search.config import SearchConfig, bind_call_config

RESULTS = []
BASE = 'https://owner-scope.invalid'


class Raw:
    def __init__(self, body: bytes, content_encoding: str = ''):
        self._body = body
        self._encoding = content_encoding
        self._sent = False

    def stream(self, chunk_size=65536, decode_content=False):
        if self._sent:
            return
        self._sent = True
        body = self._body
        if decode_content and self._encoding.lower() == 'gzip':
            body = gzip.decompress(body)
        for start in range(0, len(body), chunk_size):
            yield body[start:start + chunk_size]

    def read(self, amount=-1):
        if self._sent:
            return b''
        self._sent = True
        return self._body if amount is None or amount < 0 else self._body[:amount]

    def close(self):
        pass


def response(request, status=200, headers=None, body=b'', *, content_encoding='',
             content_consumed=True):
    headers = dict(headers or {})
    if status not in (301, 302, 303, 307, 308):
        headers.setdefault('Content-Length', str(len(body)))
    result = Response()
    result.request = request
    result.url = request.url
    result.status_code = status
    result.headers = CaseInsensitiveDict(headers)
    result.encoding = 'utf-8'
    result.raw = Raw(body, content_encoding)
    result._content = body
    result._content_consumed = content_consumed
    return result


def wire_response(request, body, *, headers, status=200):
    """A real urllib3 HTTPResponse raw, with the real requests decoder path."""
    raw = HTTPResponse(body=io.BytesIO(body), headers=headers, status=status,
                       preload_content=False, decode_content=True)
    result = Response()
    result.request = request
    result.url = request.url
    result.status_code = status
    result.headers = CaseInsensitiveDict(headers)
    result.encoding = 'utf-8'
    result.raw = raw
    result._content = False
    result._content_consumed = False
    return result


def body_text(number, prefix='PUBLIC_BODY'):
    return f'{prefix}_{number}_' + 'x' * 120


class Server:
    def __init__(self, responder):
        self.responder = responder
        self.calls = []

    def send(self, request, **_kwargs):
        self.calls.append(request.url)
        return self.responder(request, self.calls)


def forbidden(*_args, **_kwargs):
    raise AssertionError('controlled probe forbids real network')


@contextmanager
def env(server, cache, cfg, *, patches=(), binding=None):
    with ExitStack() as stack:
        stack.enter_context(patch.object(socket, 'getaddrinfo', forbidden))
        stack.enter_context(patch.object(socket.socket, 'connect', forbidden))
        stack.enter_context(patch.object(socket.socket, 'connect_ex', forbidden))
        if server is not None:
            stack.enter_context(patch.object(HTTPAdapter, 'send', server.send))
        stack.enter_context(patch.object(utils, '_host_is_safe', lambda _host: True))
        stack.enter_context(patch.object(core, '_host_is_safe', lambda _host: True))
        stack.enter_context(patch.object(core, '_fetch_cache', cache))
        stack.enter_context(patch.object(core, '_should_fetch', lambda *_a, **_k: True))
        stack.enter_context(patch.object(core, '_is_known_spa', lambda _url: False))
        for target, name, value in patches:
            stack.enter_context(patch.object(target, name, value))
        stack.enter_context(bind_call_config(cfg))
        if binding is not None:
            stack.enter_context(binding.activate())
        yield


def fetch(url, server, cache, cfg, *, max_chars=1000, patches=(), binding=None):
    before = cache.stats
    diag = {}
    with env(server, cache, cfg, patches=patches, binding=binding):
        text = core.fetch_page_content(url, max_chars=max_chars, diag=diag)
    after = cache.stats
    return {
        'text': text,
        'diag': diag,
        'hits': after['hits'] - before['hits'],
        'misses': after['misses'] - before['misses'],
        'puts': after['puts'] - before['puts'],
        'size': after['size'],
        'sends': len(server.calls) if server is not None else 0,
        'urls': list(server.calls) if server is not None else [],
    }


def run_case(name, fn):
    try:
        observation = fn()
        observation['scenario'] = name
        observation['result'] = observation.pop('status', 'PASS')
        RESULTS.append(observation)
        print('CANDIDATE_CACHE ' + json.dumps(observation, sort_keys=True), flush=True)
    except Exception as error:
        observation = {'scenario': name, 'result': 'FAIL',
                       'error': f'{type(error).__name__}: {error}'}
        RESULTS.append(observation)
        print('CANDIDATE_CACHE ' + json.dumps(observation, sort_keys=True), flush=True)


def _cache_cfg(**kwargs):
    values = dict(fetch_max_chars_search=1000, fetch_url_deadline_secs=0,
                  skip_domains=set(), filter_enabled=False)
    values.update(kwargs)
    return SearchConfig(**values), utils._FetchCache(ttl=600, max_size=32, name='candidate-probe')


def case_public_queryless():
    cfg, cache = _cache_cfg()
    server = Server(lambda req, calls: response(
        req, 200, {'Content-Type': 'text/plain; charset=utf-8',
                   'Cache-Control': 'public, max-age=60'}, body_text(len(calls)).encode()))
    first = fetch(BASE + '/public', server, cache, cfg)
    second = fetch(BASE + '/public', server, cache, cfg)
    assert first['text'] and second['text']
    assert first['sends'] == 1 and second['sends'] == 1
    assert second['hits'] == 1 and second['misses'] >= 1
    assert body_text(1) in second['text'] and body_text(2) not in second['text']
    return {'first': first, 'second': second, 'cache_size': cache.size}


def case_public_two_owners():
    from lib.search.browser_scope import SearchBrowserBinding

    cfg, cache = _cache_cfg()
    server = Server(lambda req, calls: response(
        req, 200, {'Content-Type': 'text/plain; charset=utf-8',
                   'Cache-Control': 'public, max-age=60'}, body_text(len(calls), 'PUBLIC_OWNER').encode()))
    a = fetch(BASE + '/public-owner', server, cache, cfg,
              binding=SearchBrowserBinding('101', 'device-a', ''))
    b = fetch(BASE + '/public-owner', server, cache, cfg,
              binding=SearchBrowserBinding('202', 'device-b', ''))
    assert a['text'] and b['text']
    assert a['sends'] == 1 and b['sends'] == 1
    assert b['hits'] == 1 and cache.size == 1
    assert 'PUBLIC_OWNER_1' in a['text'] and 'PUBLIC_OWNER_1' in b['text']
    return {'a': a, 'b': b, 'cache_size': cache.size}


def case_public_no_expiry():
    cfg, cache = _cache_cfg()
    server = Server(lambda req, calls: response(
        req, 200, {'Content-Type': 'text/plain; charset=utf-8',
                   'Cache-Control': 'public'}, body_text(len(calls), 'PUBLIC_NO_EXPIRY').encode()))
    first = fetch(BASE + '/public-no-expiry', server, cache, cfg)
    second = fetch(BASE + '/public-no-expiry', server, cache, cfg)
    return {'status': 'OBSERVE', 'first': first, 'second': second,
            'cache_size': cache.size,
            'observation': 'public without max-age/Expires is admitted for the cache TTL; '
                           'HTTP heuristic freshness policy is not proven here'}


def case_request_authorization_header():
    cfg, cache = _cache_cfg()
    server = Server(lambda req, calls: response(
        req, 200, {'Content-Type': 'text/plain; charset=utf-8',
                   'Cache-Control': 'public, max-age=60'},
        body_text(len(calls), 'AUTHORIZATION').encode()))
    with patch.dict(utils._session.headers, {'Authorization': 'Bearer synthetic-probe'}, clear=False):
        first = fetch(BASE + '/authorization', server, cache, cfg)
        second = fetch(BASE + '/authorization', server, cache, cfg)
    assert first['text'] and second['text']
    assert second['sends'] == 2 and second['hits'] == 0 and cache.size == 0
    return {'first': first, 'second': second, 'cache_size': cache.size}


def case_public_zero_limit():
    cfg, cache = _cache_cfg()
    server = Server(lambda req, calls: response(
        req, 200, {'Content-Type': 'text/plain; charset=utf-8',
                   'Cache-Control': 'public, max-age=60'}, body_text(len(calls)).encode()))
    first = fetch(BASE + '/public-zero', server, cache, cfg, max_chars=0)
    second = fetch(BASE + '/public-zero', server, cache, cfg, max_chars=0)
    assert first['text'] and second['text']
    assert second['hits'] == 0 and second['sends'] == 2 and cache.size == 0
    assert body_text(2) in second['text']
    return {'first': first, 'second': second}


def case_query_page():
    cfg, cache = _cache_cfg()
    server = Server(lambda req, calls: response(
        req, 200, {'Content-Type': 'text/plain; charset=utf-8',
                   'Cache-Control': 'public, max-age=60'}, body_text(len(calls)).encode()))
    first = fetch(BASE + '/page?page=2', server, cache, cfg)
    second = fetch(BASE + '/page?page=2', server, cache, cfg)
    assert first['text'] and second['text']
    assert second['hits'] == 0 and second['sends'] == 2 and cache.size == 0
    assert body_text(2) in second['text']
    return {'first': first, 'second': second}


def case_query_revoked():
    cfg, cache = _cache_cfg()

    def responder(req, calls):
        if len(calls) > 1:
            return response(req, 403, {'Content-Type': 'text/plain'}, b'forbidden')
        return response(req, 200, {'Content-Type': 'text/plain; charset=utf-8',
                                   'Cache-Control': 'public, max-age=60'},
                        body_text(len(calls), 'SIGNED').encode())

    server = Server(responder)
    signed_url = BASE + '/signed?token=synthetic-revocable'
    first = fetch(signed_url, server, cache, cfg)
    second = fetch(signed_url, server, cache, cfg)
    assert first['text'] and second['text'] is None
    assert second['diag'].get('http_status') == 403
    assert second['sends'] == 2 and cache.size == 0
    return {'first': first, 'second': second}


def case_header_matrix():
    header_cases = {
        'private': {'Cache-Control': 'private, max-age=60'},
        'no-store': {'Cache-Control': 'no-store, public, max-age=60'},
        'no-cache': {'Cache-Control': 'no-cache, public, max-age=60'},
        'vary': {'Cache-Control': 'public, max-age=60', 'Vary': 'Accept'},
        'set-cookie': {'Cache-Control': 'public, max-age=60', 'Set-Cookie': 'synthetic=1'},
        'no-public': {'Cache-Control': 'max-age=60'},
        'max-age-zero': {'Cache-Control': 'public, max-age=0'},
        'age-stale': {'Cache-Control': 'public, max-age=60', 'Age': '61'},
    }
    records = {}
    for label, headers in header_cases.items():
        cfg, cache = _cache_cfg()
        merged = {'Content-Type': 'text/plain; charset=utf-8', **headers}
        server = Server(lambda req, calls, _h=merged: response(
            req, 200, _h, body_text(len(calls), label.upper()).encode()))
        first = fetch(BASE + f'/headers/{label}', server, cache, cfg)
        second = fetch(BASE + f'/headers/{label}', server, cache, cfg)
        assert first['text'] and second['text']
        assert second['hits'] == 0 and second['sends'] == 2 and cache.size == 0, label
        assert body_text(2, label.upper()) in second['text']
        records[label] = {'hits': second['hits'], 'sends': second['sends'],
                          'cache_size': cache.size}
    return {'cases': records}


def _redirect_server(final_headers, final_path='/final', ban_hops=False):
    cfg_box = {}

    def responder(req, calls):
        if req.url.endswith('/redirect'):
            if ban_hops:
                cfg_box['cfg'].skip_domains = {'banned.invalid'}
                return response(req, 302, {'Location': 'https://banned.invalid/final'})
            return response(req, 302, {'Location': final_path})
        body = body_text(len(calls), 'REDIRECT').encode()
        return response(req, 200, {'Content-Type': 'text/plain; charset=utf-8',
                                   **final_headers}, body)
    return Server(responder), cfg_box


def case_redirect_public():
    cfg, cache = _cache_cfg()
    server, _ = _redirect_server({'Cache-Control': 'public, max-age=60'})
    first = fetch(BASE + '/redirect', server, cache, cfg)
    second = fetch(BASE + '/redirect', server, cache, cfg)
    assert first['text'] and second['text']
    assert first['sends'] == 2 and second['sends'] == 2
    assert second['hits'] == 1 and cache.size == 1
    assert 'REDIRECT_1' not in second['text'] and 'REDIRECT_2' in second['text']
    return {'first': first, 'second': second, 'cache_size': cache.size}


def case_redirect_private_or_query():
    records = {}
    for label, headers, path in (
            ('private', {'Cache-Control': 'private, max-age=60'}, '/final'),
            ('query', {'Cache-Control': 'public, max-age=60'}, '/final?x=1')):
        cfg, cache = _cache_cfg()
        server, _ = _redirect_server(headers, final_path=path)
        first = fetch(BASE + '/redirect', server, cache, cfg)
        second = fetch(BASE + '/redirect', server, cache, cfg)
        assert first['text'] and second['text']
        assert second['hits'] == 0 and second['sends'] == 4 and cache.size == 0, label
        records[label] = {'sends': second['sends'], 'hits': second['hits'],
                          'cache_size': cache.size}
    return {'cases': records}


def case_redirect_hop_ban():
    cfg, cache = _cache_cfg()
    server, box = _redirect_server({'Cache-Control': 'public, max-age=60'}, ban_hops=True)
    box['cfg'] = cfg
    result = fetch(BASE + '/redirect', server, cache, cfg)
    assert result['text'] is None
    assert result['diag'].get('reason') == 'skip_domain'
    assert result['sends'] == 1 and cache.size == 0
    return result


def case_reader_no_cache():
    cfg, cache = _cache_cfg()
    calls = []

    class Reader:
        name = 'probe-reader'
        def read(self, url, **_kwargs):
            calls.append(url)
            return body_text(len(calls), 'READER')

    reader = Reader()
    patches = [(core, '_get_reader', lambda _url: reader)]
    first = fetch(BASE + '/reader', None, cache, cfg, patches=patches)
    second = fetch(BASE + '/reader', None, cache, cfg, patches=patches)
    assert first['text'] and second['text']
    assert len(calls) == 2 and second['hits'] == 0 and cache.size == 0
    return {'reader_calls': len(calls), 'first': first, 'second': second}


def case_browser_no_cache():
    cfg, cache = _cache_cfg()
    calls = []

    def browser(_url, _max_chars, reason='unknown'):
        calls.append(reason)
        return BrowserFetchResult('ok', body_text(len(calls), 'BROWSER'), 200)

    patches = [(core, '_do_request', lambda *_a, **_k: (_ for _ in ()).throw(HttpError(403, BASE))),
               (core, '_try_browser_fetch', browser)]
    first = fetch(BASE + '/browser', None, cache, cfg, patches=patches)
    second = fetch(BASE + '/browser', None, cache, cfg, patches=patches)
    assert first['text'] and second['text']
    assert len(calls) == 2 and second['hits'] == 0 and cache.size == 0
    return {'browser_calls': len(calls), 'first': first, 'second': second}


def case_auth_owner_and_revocation():
    from lib.search.browser_scope import SearchBrowserBinding

    cfg, cache = _cache_cfg()
    calls = []
    authorized = {'101': True, '202': True}

    class Auth:
        def match_source(self, _url):
            return {'domain': 'owner-scope.invalid', 'access_strategy': 'cookies_replay',
                    'cookies': [{'name': 'synthetic', 'value': 'synthetic'}]}

    def auth_fetch(_url, _source, _max_chars, _timeout):
        from lib.search.browser_scope import current_browser_identity
        owner = current_browser_identity().user_id
        calls.append(owner)
        if not authorized.get(owner):
            return None
        return body_text(len(calls), f'AUTH_{owner}')

    patches = [(core, 'get_auth_source_provider', lambda: Auth()),
               (core, '_try_authenticated_fetch', auth_fetch),
               (core, '_do_request', lambda *_a, **_k: (_ for _ in ()).throw(HttpError(403, BASE)))]
    a_binding = SearchBrowserBinding('101', 'device-a', '')
    b_binding = SearchBrowserBinding('202', 'device-b', '')
    a1 = fetch(BASE + '/auth', None, cache, cfg, patches=patches, binding=a_binding)
    b1 = fetch(BASE + '/auth', None, cache, cfg, patches=patches, binding=b_binding)
    a2 = fetch(BASE + '/auth', None, cache, cfg, patches=patches, binding=a_binding)
    assert a1['text'] and b1['text'] and a2['text']
    assert 'AUTH_101' in a1['text'] and 'AUTH_202' in b1['text']
    assert 'AUTH_202' not in a1['text'] and 'AUTH_101' not in b1['text']
    assert cache.size == 0 and a2['hits'] == 0
    authorized['101'] = False
    revoked = fetch(BASE + '/auth', None, cache, cfg, patches=patches, binding=a_binding)
    assert revoked['text'] is None and revoked['diag'].get('http_status') == 403
    assert calls.count('101') >= 3 and cache.size == 0
    return {'auth_calls': calls, 'a1': a1, 'b1': b1, 'a2': a2, 'revoked': revoked}


def case_policy_hot_update():
    cfg, cache = _cache_cfg()
    server = Server(lambda req, calls: response(
        req, 200, {'Content-Type': 'text/plain; charset=utf-8',
                   'Cache-Control': 'public, max-age=60'}, body_text(len(calls)).encode()))
    first = fetch(BASE + '/policy', server, cache, cfg)
    cfg.skip_domains = {'owner-scope.invalid'}
    second = fetch(BASE + '/policy', server, cache, cfg)
    assert first['text'] and second['text'] is None
    assert second['diag'].get('reason') == 'skip_domain'
    assert second['sends'] == 1 and cache.size == 1
    return {'first': first, 'second': second}


def case_policy_identity_change():
    cfg, cache = _cache_cfg()
    server = Server(lambda req, calls: response(
        req, 200, {'Content-Type': 'text/plain; charset=utf-8',
                   'Cache-Control': 'public, max-age=60'}, body_text(len(calls)).encode()))
    first = fetch(BASE + '/identity', server, cache, cfg)
    cfg.allow_private_hosts = {'changed.invalid'}
    second = fetch(BASE + '/identity', server, cache, cfg)
    assert first['text'] and second['text']
    assert second['sends'] == 2 and second['hits'] == 0
    assert body_text(2) in second['text']
    return {'first': first, 'second': second}


def case_ttl_expiry():
    cfg, cache = _cache_cfg()
    clock = [1_700_000_000.0]
    fake_time = SimpleNamespace(time=lambda: clock[0])
    server = Server(lambda req, calls: response(
        req, 200, {'Content-Type': 'text/plain; charset=utf-8',
                   'Cache-Control': 'public, max-age=60'}, body_text(len(calls)).encode()))
    with patch.object(cache_mod, 'time', fake_time):
        first = fetch(BASE + '/ttl', server, cache, cfg)
        clock[0] += 61
        second = fetch(BASE + '/ttl', server, cache, cfg)
    assert first['text'] and second['text']
    assert second['sends'] == 2 and second['hits'] == 0
    assert body_text(2) in second['text']
    return {'first': first, 'second': second}


def case_length_mismatch():
    records = {}
    for label, declared in (('short', 40), ('long', 400)):
        cfg, cache = _cache_cfg()
        server = Server(lambda req, calls, _n=declared: response(
            req, 200, {'Content-Type': 'text/plain; charset=utf-8',
                       'Cache-Control': 'public, max-age=60',
                       'Content-Length': str(_n)},
            body_text(len(calls), label.upper()).encode()))
        first = fetch(BASE + f'/length/{label}', server, cache, cfg)
        second = fetch(BASE + f'/length/{label}', server, cache, cfg)
        assert first['text'] and second['text']
        assert second['sends'] == 2 and second['hits'] == 0 and cache.size == 0, label
        assert body_text(2, label.upper()) in second['text']
        records[label] = {'sends': second['sends'], 'hits': second['hits'],
                          'cache_size': cache.size}
    return {'cases': records}


def case_oversize():
    cfg, cache = _cache_cfg(fetch_max_bytes=80)
    server = Server(lambda req, calls: response(
        req, 200, {'Content-Type': 'text/plain; charset=utf-8',
                   'Cache-Control': 'public, max-age=60'},
        (body_text(len(calls)) + 'y' * 300).encode()))
    first = fetch(BASE + '/oversize', server, cache, cfg)
    second = fetch(BASE + '/oversize', server, cache, cfg)
    assert first['text'] is None and second['text'] is None
    assert second['sends'] == 2 and cache.size == 0
    return {'first': first, 'second': second}


def case_gzip_public():
    cfg, cache = _cache_cfg()
    body = body_text(1, 'GZIP').encode()
    compressed = gzip.compress(body)
    headers = {'Content-Type': 'text/plain; charset=utf-8',
               'Cache-Control': 'public, max-age=60',
               'Content-Encoding': 'gzip', 'Content-Length': str(len(compressed))}
    server = Server(lambda req, _calls: wire_response(req, compressed, headers=headers))
    first = fetch(BASE + '/gzip', server, cache, cfg)
    second = fetch(BASE + '/gzip', server, cache, cfg)
    assert first['text'] and second['text']
    assert second['sends'] == 1 and second['hits'] == 1
    assert 'GZIP_1' in second['text']
    return {'first': first, 'second': second, 'cache_size': cache.size}


def case_gzip_missing_trailer():
    cfg, cache = _cache_cfg()
    compressed = gzip.compress(body_text(1, 'GZIP_TRUNC').encode())[:-8]
    headers = {'Content-Type': 'text/plain; charset=utf-8',
               'Cache-Control': 'public, max-age=60',
               'Content-Encoding': 'gzip', 'Content-Length': str(len(compressed))}
    server = Server(lambda req, _calls: wire_response(req, compressed, headers=headers))
    first = fetch(BASE + '/gzip-truncated', server, cache, cfg)
    second = fetch(BASE + '/gzip-truncated', server, cache, cfg)
    assert second['sends'] == 2 and second['hits'] == 0 and cache.size == 0
    assert first['text'] == second['text']
    return {'first': first, 'second': second, 'cache_size': cache.size}


def _chunked_body(chunks, terminator=True):
    out = bytearray()
    for chunk in chunks:
        out += f'{len(chunk):x}'.encode() + b'\r\n' + chunk + b'\r\n'
    if terminator:
        out += b'0\r\n\r\n'
    return bytes(out)


def case_chunked_complete():
    cfg, cache = _cache_cfg()
    body = _chunked_body([b'CHUNKED_' + b'x' * 60, b'TAIL_' + b'y' * 60])
    headers = {'Content-Type': 'text/plain; charset=utf-8',
               'Cache-Control': 'public, max-age=60',
               'Transfer-Encoding': 'chunked'}
    server = Server(lambda req, _calls: wire_response(req, body, headers=headers))
    first = fetch(BASE + '/chunked', server, cache, cfg)
    second = fetch(BASE + '/chunked', server, cache, cfg)
    assert first['text'] and second['text']
    assert second['sends'] == 2 and second['hits'] == 0 and cache.size == 0
    assert first['text'] == second['text']
    return {'first': first, 'second': second, 'cache_size': cache.size,
            'observation': 'complete chunked body is readable but deliberately uncached'}


def case_chunked_missing_terminator():
    cfg, cache = _cache_cfg()
    body = _chunked_body([b'CHUNKED_TRUNC_' + b'x' * 60], terminator=False)
    headers = {'Content-Type': 'text/plain; charset=utf-8',
               'Cache-Control': 'public, max-age=60',
               'Transfer-Encoding': 'chunked'}
    server = Server(lambda req, _calls: wire_response(req, body, headers=headers))
    first = fetch(BASE + '/chunked-truncated', server, cache, cfg)
    second = fetch(BASE + '/chunked-truncated', server, cache, cfg)
    assert second['sends'] == 2 and second['hits'] == 0 and cache.size == 0
    assert first['text'] == second['text']
    return {'first': first, 'second': second, 'cache_size': cache.size}


def case_close_delimited():
    cfg, cache = _cache_cfg()
    body = body_text(1, 'CLOSE_DELIMITED').encode()
    headers = {'Content-Type': 'text/plain; charset=utf-8',
               'Cache-Control': 'public, max-age=60'}
    server = Server(lambda req, _calls: wire_response(req, body, headers=headers))
    first = fetch(BASE + '/close-delimited', server, cache, cfg)
    second = fetch(BASE + '/close-delimited', server, cache, cfg)
    assert first['text'] and second['text']
    assert second['sends'] == 2 and second['hits'] == 0 and cache.size == 0
    return {'first': first, 'second': second, 'cache_size': cache.size}


def case_no_wire_proof():
    cfg, cache = _cache_cfg()
    calls = []

    def fake_request(url, *_args, **_kwargs):
        calls.append(url)
        body = body_text(len(calls), 'NO_WIRE_PROOF').encode()
        req = __import__('requests').Request('GET', url).prepare()
        resp = response(req, 200, {'Content-Type': 'text/plain; charset=utf-8',
                                   'Cache-Control': 'public, max-age=60'}, body)
        return resp, body

    patches = [(core, '_do_request', fake_request)]
    first = fetch(BASE + '/no-wire-proof', None, cache, cfg, patches=patches)
    second = fetch(BASE + '/no-wire-proof', None, cache, cfg, patches=patches)
    assert first['text'] and second['text']
    assert second['hits'] == 0 and cache.size == 0 and len(calls) == 2
    return {'first': first, 'second': second, 'cache_size': cache.size,
            'wire_calls': calls}


def case_preread_gzip():
    cfg, cache = _cache_cfg()
    body = gzip.compress(body_text(1, 'PREREAD_GZIP').encode())
    headers = {'Content-Type': 'text/plain; charset=utf-8',
               'Cache-Control': 'public, max-age=60',
               'Content-Encoding': 'gzip', 'Content-Length': str(len(body))}

    def responder(req, _calls):
        result = wire_response(req, body, headers=headers)
        result.raw.read(1)  # pre-read raw: no zero-position provenance
        return result

    server = Server(responder)
    first = fetch(BASE + '/preread-gzip', server, cache, cfg)
    second = fetch(BASE + '/preread-gzip', server, cache, cfg)
    assert second['sends'] == 2 and second['hits'] == 0 and cache.size == 0
    assert first['text'] == second['text']
    return {'first': first, 'second': second, 'cache_size': cache.size}


def case_multiple_encoding():
    cfg, cache = _cache_cfg()
    body = body_text(1, 'MULTI_ENCODING').encode()
    headers = {'Content-Type': 'text/plain; charset=utf-8',
               'Cache-Control': 'public, max-age=60',
               'Content-Encoding': 'gzip, gzip',
               'Content-Length': str(len(body))}
    server = Server(lambda req, _calls: wire_response(req, body, headers=headers))
    first = fetch(BASE + '/multi-encoding', server, cache, cfg)
    second = fetch(BASE + '/multi-encoding', server, cache, cfg)
    assert second['hits'] == 0 and cache.size == 0
    assert first['text'] == second['text']
    return {'first': first, 'second': second, 'cache_size': cache.size}


def case_negative_proof():
    cache = utils._FetchCache(ttl=600, max_size=10, name='negative')
    cache.put(BASE + '/forged', 'synthetic forged content')
    assert cache.size == 0 and cache.get(BASE + '/forged') is None
    return {'cache_size': cache.size, 'get': cache.get(BASE + '/forged')}


def case_concurrent_public():
    cfg, cache = _cache_cfg()
    server = Server(lambda req, _calls: response(
        req, 200, {'Content-Type': 'text/plain; charset=utf-8',
                   'Cache-Control': 'public, max-age=60'}, body_text(1, 'CONCURRENT').encode()))
    results = []
    lock = threading.Lock()

    with env(server, cache, cfg):
        def one():
            before = cache.stats
            diag = {}
            with bind_call_config(cfg):
                text = core.fetch_page_content(BASE + '/concurrent', max_chars=1000,
                                               diag=diag)
            after = cache.stats
            result = {'text': text, 'diag': diag,
                      'hits': after['hits'] - before['hits'],
                      'misses': after['misses'] - before['misses']}
            with lock:
                results.append(result)

        threads = [threading.Thread(target=one) for _ in range(4)]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
    assert len(results) == 4 and all(r['text'] for r in results)
    assert cache.size <= 1 and len(server.calls) >= 1
    return {'results': results, 'cache_size': cache.size, 'sends': len(server.calls)}


def main():
    cases = [
        ('public-queryless', case_public_queryless),
        ('public-two-owners', case_public_two_owners),
        ('public-no-expiry', case_public_no_expiry),
        ('request-authorization-header', case_request_authorization_header),
        ('public-zero-limit', case_public_zero_limit),
        ('query-page', case_query_page),
        ('query-revoked', case_query_revoked),
        ('header-matrix', case_header_matrix),
        ('redirect-public', case_redirect_public),
        ('redirect-private-query', case_redirect_private_or_query),
        ('redirect-hop-ban', case_redirect_hop_ban),
        ('reader-no-cache', case_reader_no_cache),
        ('browser-no-cache', case_browser_no_cache),
        ('auth-owner-revocation', case_auth_owner_and_revocation),
        ('policy-hot-update', case_policy_hot_update),
        ('policy-identity-change', case_policy_identity_change),
        ('ttl-expiry', case_ttl_expiry),
        ('length-mismatch', case_length_mismatch),
        ('oversize', case_oversize),
        ('gzip-public', case_gzip_public),
        ('gzip-missing-trailer', case_gzip_missing_trailer),
        ('chunked-complete', case_chunked_complete),
        ('chunked-missing-terminator', case_chunked_missing_terminator),
        ('close-delimited', case_close_delimited),
        ('no-wire-proof', case_no_wire_proof),
        ('preread-gzip', case_preread_gzip),
        ('multiple-encoding', case_multiple_encoding),
        ('negative-proof', case_negative_proof),
        ('concurrent-public', case_concurrent_public),
    ]
    for name, fn in cases:
        run_case(name, fn)
    print(json.dumps({'results': RESULTS,
                      'pass': sum(r['result'] == 'PASS' for r in RESULTS),
                      'fail': sum(r['result'] == 'FAIL' for r in RESULTS),
                      'observe': sum(r['result'] == 'OBSERVE' for r in RESULTS)},
                     indent=2))
    return 0 if all(r['result'] != 'FAIL' for r in RESULTS) else 1


if __name__ == '__main__':
    raise SystemExit(main())
