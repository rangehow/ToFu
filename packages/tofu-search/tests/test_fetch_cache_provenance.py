"""Preview-cache provenance and owner-policy regression tests, offline.

Requests follows real redirects through the guarded adapter; the injected
transport is the only wire boundary and records every attempted send.
"""
from concurrent.futures import ThreadPoolExecutor
from dataclasses import replace
import threading

import pytest
import requests

from tofu_search.config import SearchConfig, bind_call_config
from tofu_search.fetch import core, http, utils

pytestmark = pytest.mark.unit


@pytest.fixture
def source(monkeypatch):
    sends = []
    routes = {
        'https://start.example/start': (302, {'Location': '/relative'} , b''),
        'https://start.example/relative': (302, {'Location': 'https://blocked.example/final'}, b''),
        'https://blocked.example/final': (200, {'Content-Type': 'application/json'},
                                          b'{"content":"source behind the blocked final destination"}'),
        'https://start.example/date': (302, {'Location': 'https://blocked.example/date'}, b''),
        'https://blocked.example/date': (200, {'Content-Type': 'text/html'},
            b'<meta property="article:published_time" content="2024-04-03T01:02:03Z">'),
        'https://start.example/doc': (200, {'Content-Type': 'text/html'}, b'<html>document</html>'),
        'https://start.example/doc.md': (302, {'Location': 'https://blocked.example/doc.md'}, b''),
        'https://blocked.example/doc.md': (200, {'Content-Type': 'text/markdown'},
                                           b'# An alternate source with sufficient complete content'),
        'https://gitlab.example/g/r/-/raw/main/file.json': (200, {'Content-Type': 'application/json'},
                                                           b'{"content":"rewritten GitLab raw source content"}'),
    }

    def transport(_adapter, _wire_send, request, **_kwargs):
        sends.append(request.url)
        status, headers, body = routes[request.url]
        response = requests.Response()
        response.url = request.url
        response.request = request
        response.status_code = status
        response.headers.update(headers)
        response.headers.setdefault('Cache-Control', 'public')
        response._content = body
        response._content_consumed = True
        return response

    config = SearchConfig(requests_transport=transport, block_private_addresses=False,
                          proxy_url='', proxy_dual_attempt=False)
    cache = utils._FetchCache()
    monkeypatch.setattr(core, '_fetch_cache', cache)
    monkeypatch.setattr(http, '_fetch_cache', cache)
    monkeypatch.setattr(core, '_html_head_cache', utils._FetchCache())
    monkeypatch.setattr(core, '_get_reader', lambda _url: None)
    monkeypatch.setattr(core, '_try_browser_fetch', lambda *_a, **_kw: None)
    monkeypatch.setattr(core, '_try_playwright_fallback', lambda *_a, **_kw: None)
    return config, sends


def _read(config, url, limit=1000):
    diag = {}
    with bind_call_config(config):
        result = core.fetch_page_content(url, max_chars=limit, diag=diag)
    return result, diag


def test_cached_multihop_result_obeys_current_owner_ban(source):
    config, sends = source
    url = 'https://start.example/start'
    original, _ = _read(config, url)
    assert 'blocked final destination' in original
    assert sends == [url, 'https://start.example/relative', 'https://blocked.example/final']
    assert _read(config, url)[0] == original
    assert len(sends) == 3, 'an unchanged public policy must retain the cache hit'

    banned = replace(config, skip_domains={'blocked.example'})
    result, diag = _read(banned, url)
    assert result is None
    assert diag['reason'] == 'skip_domain'
    assert sends == [url, 'https://start.example/relative', 'https://blocked.example/final',
                     url, 'https://start.example/relative']


def test_cached_gitlab_rewrite_obeys_current_raw_path_ban(source):
    config, sends = source
    blob = 'https://gitlab.example/g/r/-/blob/main/file.json'
    raw = 'https://gitlab.example/g/r/-/raw/main/file.json'
    original, _ = _read(config, blob)
    assert 'rewritten GitLab raw' in original
    assert _read(config, blob)[0] == original
    assert sends == [raw]

    banned = replace(config, skip_domains={'gitlab.example/g/r/-/raw'})
    result, diag = _read(banned, blob)
    assert result is None
    assert diag['reason'] == 'skip_domain'
    assert sends == [raw], 'the rewritten banned source must not be sent again'


def test_authenticated_results_never_cross_concurrent_owner_bindings(source, monkeypatch):
    from tofu_search._provider_scope import ProviderBinding, auth_source_scope
    from tofu_search.fetch.playwright_pool import _pw_pool

    config, sends = source
    replays = []
    barrier = threading.Barrier(2)
    url = 'https://walled.example/private'

    class Auth:
        def __init__(self, owner):
            self.owner = owner

        def match_source(self, _url):
            return {'domain': 'walled.example', 'access_strategy': 'cookies_replay',
                    'cookies': [{'name': 'owner', 'value': self.owner}]}

    def replay(_url, *, cookies, **_kwargs):
        owner = cookies[0]['value']
        replays.append(owner)
        return 'private document for owner ' + owner + ' -- ' + 'sensitive content ' * 5

    monkeypatch.setattr(_pw_pool, 'fetch_authenticated', replay)

    def use_owner(owner):
        with bind_call_config(config), auth_source_scope.activate((ProviderBinding(Auth(owner)), True)):
            first = core.fetch_page_content(url, max_chars=1000)
            barrier.wait(timeout=5)
            second = core.fetch_page_content(url, max_chars=1000)
        return first, second

    with ThreadPoolExecutor(max_workers=2) as pool:
        a = pool.submit(use_owner, 'A')
        b = pool.submit(use_owner, 'B')
        a_values, b_values = a.result(), b.result()
    assert all('owner A' in result and 'owner B' not in result for result in a_values)
    assert all('owner B' in result and 'owner A' not in result for result in b_values)
    assert sorted(replays) == ['A', 'A', 'B', 'B']
    assert sends == [], 'credentialed browser replay must not fall through to anonymous network'


def test_cached_html_head_obeys_current_owner_ban(source):
    config, sends = source
    url = 'https://start.example/date'
    with bind_call_config(config):
        assert core.get_publish_date_from_url(url) == '2024-04-03'
        assert core.get_publish_date_from_url(url) == '2024-04-03'
    assert sends == [url, 'https://blocked.example/date']
    with bind_call_config(replace(config, skip_domains={'blocked.example'})):
        assert core.get_publish_date_from_url(url) == ''
    assert sends == [url, 'https://blocked.example/date', url]


def test_direct_full_read_does_not_use_preview_cache(source):
    config, sends = source
    url = 'https://start.example/start'
    assert _read(config, url)[0]
    banned = replace(config, skip_domains={'blocked.example'})
    result, diag = _read(banned, url, limit=0)
    assert result is None and diag['reason'] == 'skip_domain'
    assert sends == [url, 'https://start.example/relative', 'https://blocked.example/final',
                     url, 'https://start.example/relative']


def test_cache_owner_certifies_real_guarded_hops_and_current_policy(source):
    from tofu_search.fetch.cache import capture_fetch_cache

    config, sends = source
    url = 'https://start.example/start'
    cache = utils._FetchCache()
    with bind_call_config(config), capture_fetch_cache(url, url) as capture:
        response, body = http.do_request(url, 5)
        proof = capture.certify(response)
        assert proof is not None
        cache.put(url, body.decode(), provenance=proof)
        assert cache.get(url, request_url=url) == body.decode()
        assert cache.stats['hits'] == 1
    assert sends == [url, 'https://start.example/relative', 'https://blocked.example/final']
    with bind_call_config(replace(config, skip_domains={'blocked.example'})):
        assert cache.get(url, request_url=url) is None
    with bind_call_config(config):
        assert cache.get(url, request_url=url) == body.decode(), 'restored policy may reuse its proof'
    assert len(sends) == 3, 'cache authorization performs no extra network send'


def test_unproven_legacy_and_partial_entries_are_misses(source):
    import time
    from tofu_search.fetch.cache import capture_fetch_cache

    config, _sends = source
    url = 'https://start.example/start'
    cache = utils._FetchCache()
    with bind_call_config(config), capture_fetch_cache(url, url) as capture:
        response, body = http.do_request(url, 5)
        proof = capture.certify(response)
        assert proof is not None
        cache.put(url, body.decode(), provenance=proof, diagnostics={'truncated': True})
        assert cache.get(url, request_url=url) is None
        cache.put(url, body.decode())
        assert cache.get(url, request_url=url) is None
        cache._data[url] = (body.decode(), time.time() + 600)
        assert cache.get(url, request_url=url) is None


def test_provenance_rejects_unobserved_or_tampered_history(source):
    import copy
    from tofu_search.fetch.cache import FetchCacheProvenance, capture_fetch_cache

    config, _sends = source
    url = 'https://start.example/start'
    with bind_call_config(config), capture_fetch_cache(url, url) as capture:
        response, body = http.do_request(url, 5)
        proof = capture.certify(response)
        assert proof is not None
        with pytest.raises(TypeError):
            FetchCacheProvenance()
        forged = copy.copy(proof)
        cache = utils._FetchCache()
        cache.put(url, body.decode(), provenance=forged)
        assert cache.get(url, request_url=url) is None
        response.history = []
        assert capture.certify(response) is None


def test_cache_kind_and_private_http_cannot_share_entries(source):
    from tofu_search.fetch.cache import capture_fetch_cache

    config, _sends = source
    url = 'https://start.example/start'
    cache = utils._FetchCache()
    with bind_call_config(config), capture_fetch_cache(url, url) as capture:
        response, body = http.do_request(url, 5)
        proof = capture.certify(response)
        cache.put(url, body.decode(), provenance=proof)
        assert cache.get(url, request_url=url, kind='head') is None
        response.headers['Cache-Control'] = 'private'
        assert capture.certify(response) is None


def test_combined_document_and_alternate_provenance_is_required(source):
    from tofu_search.fetch.cache import capture_fetch_cache

    config, sends = source
    url = 'https://start.example/doc'
    alternate = url + '.md'
    cache = utils._FetchCache()
    with bind_call_config(config), capture_fetch_cache(url, url) as capture:
        document, _ = http.do_request(url, 5)
        document_proof = capture.certify(document)
        result, body = http.do_request(alternate, 5)
        alternate_proof = capture.certify(result, start_url=alternate)
        assert document_proof and alternate_proof
        cache.put(url, body.decode(), provenance=alternate_proof)
        assert cache.get(url, request_url=url) is None, 'alternate alone omits its declaring page'
        proof = capture.combine(document_proof, alternate_proof)
        cache.put(url, body.decode(), provenance=proof,
                  diagnostics={'strategy': 'declared_alternate', 'alternate_url': alternate})
        diagnostics = {}
        assert cache.get(url, request_url=url, diagnostics=diagnostics) == body.decode()
        assert diagnostics == {'strategy': 'declared_alternate', 'alternate_url': alternate}
    with bind_call_config(replace(config, skip_domains={'blocked.example'})):
        assert cache.get(url, request_url=url) is None
    assert sends == [url, alternate, 'https://blocked.example/doc.md']


def test_cache_rechecks_other_policy_identity_changes(source):
    from tofu_search.fetch.cache import capture_fetch_cache

    config, sends = source
    url = 'https://start.example/start'
    cache = utils._FetchCache()
    with bind_call_config(config), capture_fetch_cache(url, url) as capture:
        response, body = http.do_request(url, 5)
        cache.put(url, body.decode(), provenance=capture.certify(response))
        assert cache.get(url, request_url=url) == body.decode()
    for changed in (replace(config, block_private_addresses=True),
                    replace(config, allow_private_hosts={'example.test'}),
                    replace(config, fetch_max_bytes=config.fetch_max_bytes - 1),
                    replace(config, requests_transport=lambda *_a, **_kw: None)):
        with bind_call_config(changed):
            assert cache.get(url, request_url=url) is None
    assert len(sends) == 3


def test_response_cannot_be_upgraded_to_public_after_send(source):
    from tofu_search.fetch.cache import capture_fetch_cache

    config, _ = source
    url = 'https://start.example/start'
    with bind_call_config(config), capture_fetch_cache(url, url) as capture:
        response, _ = http.do_request(url, 5)
        response.headers['Cache-Control'] = 'public, max-age=60'
        assert capture.certify(response) is None



@pytest.mark.parametrize('condition', ['private', 'no-store', 'missing-public', 'vary',
                                       'set-cookie', 'request-cookie', 'authorization', 'partial'])
def test_uncertain_http_never_produces_shared_provenance(source, monkeypatch, condition):
    from tofu_search.fetch.cache import capture_fetch_cache

    config, sends = source
    original_transport = config.requests_transport
    url = 'https://blocked.example/final'

    def transport(adapter, wire_send, request, **kwargs):
        response = original_transport(adapter, wire_send, request, **kwargs)
        if condition == 'private':
            response.headers['Cache-Control'] = 'private'
        elif condition == 'no-store':
            response.headers['Cache-Control'] = 'public, no-store'
        elif condition == 'missing-public':
            del response.headers['Cache-Control']
        elif condition == 'vary':
            response.headers['Vary'] = 'Cookie'
        elif condition == 'set-cookie':
            response.headers['Set-Cookie'] = 'session=synthetic'
        elif condition == 'partial':
            response.status_code = 206
        return response

    if condition == 'request-cookie':
        monkeypatch.setitem(utils._session.headers, 'Cookie', 'session=synthetic')
    if condition == 'authorization':
        monkeypatch.setitem(utils._session.headers, 'Authorization', 'Bearer synthetic')
    config = replace(config, requests_transport=transport)
    with bind_call_config(config), capture_fetch_cache(url, url) as capture:
        response, _body = http.do_request(url, 5)
        assert capture.certify(response) is None
    assert sends == [url]


def test_proof_cannot_write_outside_its_own_capture(source):
    from tofu_search.fetch.cache import capture_fetch_cache

    config, _ = source
    url = 'https://start.example/start'
    cache = utils._FetchCache()
    with bind_call_config(config):
        with capture_fetch_cache(url, url) as capture:
            response, body = http.do_request(url, 5)
            proof = capture.certify(response)
        assert capture.certify(response) is None
        cache.put(url, body.decode(), provenance=proof)
        assert cache.get(url, request_url=url) is None
        with capture_fetch_cache(url, url):
            cache.put(url, body.decode(), provenance=proof)
            assert cache.get(url, request_url=url) is None


def test_existing_public_caches_retain_exact_stats_ttl_and_capacity_for_proven_entries(source):
    import time
    from tofu_search.fetch.cache import capture_fetch_cache

    config, sends = source
    url = 'https://start.example/start'
    cache = utils._FetchCache(ttl=600, max_size=1, name='Retention')
    with bind_call_config(config), capture_fetch_cache(url, url) as capture:
        response, body = http.do_request(url, 5)
        proof = capture.certify(response)
        cache.put(url, body.decode(), provenance=proof)
        assert cache.get(url, request_url=url) == body.decode()
        assert cache.stats == {'name': 'Retention', 'size': 1, 'max_size': 1, 'ttl': 600,
                               'hits': 1, 'misses': 0, 'hit_rate_pct': 100,
                               'ttl_expirations': 0, 'capacity_evictions': 0, 'puts': 1}
    stats = cache.stats
    assert stats['max_size'] == 1 and stats['ttl'] == 600
    assert stats['puts'] == 1, 'unchanged public cache retains its exact counters'
    assert len(sends) == 3


@pytest.mark.parametrize('kind,expected,complete', [
    ('page', 200, True),
    ('head', 200, True),
    ('page', 206, False),
    ('head', 206, False),
])
def test_partial_content_does_not_certify(source, kind, expected, complete):
    from tofu_search.fetch.cache import capture_fetch_cache

    config, sends = source
    url = 'https://blocked.example/final'
    original = config.requests_transport

    def transport(adapter, wire_send, request, **kwargs):
        response = original(adapter, wire_send, request, **kwargs)
        response.status_code = expected
        if complete:
            response.headers.pop('Content-Range', None)
        else:
            response.headers['Content-Range'] = 'bytes 0-3/15'
        return response

    config = replace(config, requests_transport=transport)
    with bind_call_config(config), capture_fetch_cache(url, url, kind=kind) as capture:
        response, _ = http.do_request(url, 5)
        assert (capture.certify(response) is not None) == complete
    assert sends == [url]


def test_nested_captures_do_not_share_guarded_sends(source):
    from tofu_search.fetch.cache import capture_fetch_cache

    config, sends = source
    url = 'https://blocked.example/final'
    with bind_call_config(config), capture_fetch_cache(url, url) as owner:
        with capture_fetch_cache(url, url) as inner:
            response, _ = http.do_request(url, 5)
            assert inner.certify(response) is not None
        assert owner.certify(response) is None
    assert sends == [url]


def test_external_rewritten_url_gets_rejected_at_hit(source):
    from tofu_search.fetch.cache import capture_fetch_cache

    config, sends = source
    doc = 'https://start.example/doc'
    rewrite = 'https://gitlab.example/g/r/-/raw/main/file.json'
    cache = utils._FetchCache()
    with bind_call_config(config), capture_fetch_cache(doc, rewrite) as capture:
        response, body = http.do_request(rewrite, 5)
        assert capture.certify(response, start_url=rewrite) is not None
        cache.put(rewrite, body.decode(), provenance=capture.certify(response, start_url=rewrite))
        assert cache.get(rewrite, request_url=doc) == body.decode()
    with bind_call_config(replace(config, skip_domains={'gitlab.example/g/r/-/raw'})):
        assert cache.get(rewrite, request_url=doc) is None
    assert sends == [rewrite]
