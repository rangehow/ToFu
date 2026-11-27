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
    import socket

    def forbid_network(*_args, **_kwargs):
        raise AssertionError('controlled cache fixture forbids DNS and sockets')
    monkeypatch.setattr(socket, 'getaddrinfo', forbid_network)
    monkeypatch.setattr(socket.socket, 'connect', forbid_network)
    monkeypatch.setattr(socket.socket, 'connect_ex', forbid_network)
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
        'https://arxiv.org/abs/2401.12345': (200, {'Content-Type': 'application/json'},
                                           b'{"content":"rewritten publicly accessible paper"}'),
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
        response.headers.setdefault('Content-Length', str(len(body)))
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
        cache.put(url, body.decode(), provenance=capture.bind_result(proof, body.decode()))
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
        cache.put(url, body.decode(), provenance=capture.bind_result(proof, body.decode()),
                  diagnostics={'truncated': True})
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
        cache.put(url, body.decode(), provenance=capture.bind_result(proof, body.decode()))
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
        cache.put(url, body.decode(), provenance=capture.bind_result(alternate_proof, body.decode()))
        assert cache.get(url, request_url=url) is None, 'alternate alone omits its declaring page'
        proof = capture.combine(document_proof, alternate_proof)
        cache.put(url, body.decode(), provenance=capture.bind_result(proof, body.decode()),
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
        cache.put(url, body.decode(), provenance=capture.bind_result(capture.certify(response), body.decode()))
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
            proof = capture.bind_result(capture.certify(response), body.decode())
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
        cache.put(url, body.decode(), provenance=capture.bind_result(proof, body.decode()))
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
        cache.put(rewrite, body.decode(), provenance=capture.bind_result(
            capture.certify(response, start_url=rewrite), body.decode()))
        assert cache.get(rewrite, request_url=doc) == body.decode()
    with bind_call_config(replace(config, skip_domains={'gitlab.example/g/r/-/raw'})):
        assert cache.get(rewrite, request_url=doc) is None
    assert sends == [rewrite]


def test_copy_context_cannot_use_capture_after_scope_exits(source):
    from contextvars import copy_context
    from tofu_search.fetch.cache import capture_fetch_cache

    config, _ = source
    url = 'https://blocked.example/final'
    cache = utils._FetchCache()
    with bind_call_config(config), capture_fetch_cache(url, url) as capture:
        response, raw = http.do_request(url, 5)
        proof = capture.bind_result(capture.certify(response), raw.decode())
        inherited = copy_context()
    def replay():
        assert capture.certify(response) is None
        cache.put(url, raw.decode(), provenance=proof)
        assert cache.get(url, request_url=url) is None
    inherited.run(replay)


@pytest.mark.parametrize('condition', ['quoted-public', 'max-age-zero', 's-maxage-zero',
                                       'unknown-secret-header', 'post-body'])
def test_http_cannot_certify_ambiguous_public_or_credentialed_requests(source, monkeypatch, condition):
    from tofu_search.fetch.cache import capture_fetch_cache

    config, sends = source
    original = config.requests_transport
    url = 'https://blocked.example/final'
    def transport(adapter, wire_send, request, **kwargs):
        response = original(adapter, wire_send, request, **kwargs)
        if condition == 'quoted-public':
            response.headers['Cache-Control'] = 'extension="before, public, after"'
        elif condition == 'max-age-zero':
            response.headers['Cache-Control'] = 'public, max-age=0'
        elif condition == 's-maxage-zero':
            response.headers['Cache-Control'] = 'public, s-maxage=0'
        return response
    if condition == 'unknown-secret-header':
        monkeypatch.setitem(utils._session.headers, 'X-API-Key', 'synthetic')
    config = replace(config, requests_transport=transport)
    with bind_call_config(config), capture_fetch_cache(url, url) as capture:
        if condition == 'post-body':
            response = utils._session.post(url, data={'password': 'synthetic'})
        else:
            response, _ = http.do_request(url, 5)
        assert capture.certify(response) is None
    assert sends == [url]


def test_equivalent_policy_sets_have_the_same_identity_and_unserializable_fails_closed():
    from tofu_search.fetch.cache import _policy_identity, _same_policy
    left = SearchConfig(allow_private_hosts=set(['a.example', 'b.example']))
    right = SearchConfig(allow_private_hosts=set(['b.example', 'a.example']))
    assert _same_policy(_policy_identity(left), _policy_identity(right))
    class Unsupported:
        def __deepcopy__(self, _memo):
            raise RuntimeError('synthetic failure')
    right.requests_transport = Unsupported()
    assert _policy_identity(right) is None


def test_captured_call_observes_live_deployment_ban_and_unblock(source):
    from tofu_search.config import configure

    config, sends = source
    url = 'https://start.example/start'
    with bind_call_config(config):
        assert core.fetch_page_content(url, max_chars=1000)
        assert core.fetch_page_content(url, max_chars=1000)
        assert len(sends) == 3
        configure(skip_domains={'blocked.example'})
        diag = {}
        assert core.fetch_page_content(url, max_chars=1000, diag=diag) is None
        assert diag['reason'] == 'skip_domain'
        assert sends == [url, 'https://start.example/relative', 'https://blocked.example/final',
                         url, 'https://start.example/relative']
        configure(skip_domains=set())
        assert core.fetch_page_content(url, max_chars=1000)
        assert len(sends) == 5, 'restoring the policy reuses the prior certified source'


def test_arxiv_rewrite_checks_both_original_and_target_before_reuse(source):
    config, sends = source
    wrapper = 'https://alphaxiv.org/abs/2401.12345'
    target = 'https://arxiv.org/abs/2401.12345'
    original, _ = _read(config, wrapper)
    assert 'publicly accessible paper' in original
    assert _read(config, wrapper)[0] == original and sends == [target]
    result, diag = _read(replace(config, skip_domains={'arxiv.org'}), wrapper)
    assert result is None and diag['reason'] == 'skip_domain' and sends == [target]
    assert _read(config, wrapper)[0] == original and sends == [target]


def test_public_cache_does_not_hide_a_later_owner_auth_source(source, monkeypatch):
    config, sends = source
    url = 'https://start.example/start'
    state = {'authorized': False, 'replays': 0}
    class Auth:
        def match_source(self, _url):
            if not state['authorized']:
                return None
            return {'domain': 'start.example', 'access_strategy': 'cookies_replay',
                    'cookies': [{'name': 'session', 'value': 'synthetic'}]}
    def replay(*_args, **_kwargs):
        state['replays'] += 1
        return 'owner-specific authorized content ' * 4
    monkeypatch.setattr(core, 'get_auth_source_provider', lambda: Auth())
    monkeypatch.setattr(core, '_try_authenticated_fetch', replay)
    public, _ = _read(config, url)
    assert public and _read(config, url)[0] == public and len(sends) == 3
    state['authorized'] = True
    private, _ = _read(config, url)
    assert private == 'owner-specific authorized content ' * 4
    assert state['replays'] == 1 and len(sends) == 3


def test_real_entry_no_store_never_populates_shared_preview(source):
    config, sends = source
    original = config.requests_transport
    url = 'https://blocked.example/final'
    def transport(adapter, wire_send, request, **kwargs):
        response = original(adapter, wire_send, request, **kwargs)
        response.headers['Cache-Control'] = 'public, no-store'
        return response
    config = replace(config, requests_transport=transport)
    first, _ = _read(config, url)
    second, _ = _read(config, url)
    assert first and second == first
    assert sends == [url, url]


def test_certificate_is_bound_to_the_admitted_result_text(source):
    from tofu_search.fetch.cache import capture_fetch_cache

    config, _ = source
    url = 'https://blocked.example/final'
    cache = utils._FetchCache()
    with bind_call_config(config), capture_fetch_cache(url, url) as capture:
        response, raw = http.do_request(url, 5)
        proof = capture.certify(response)
        bound = capture.bind_result(proof, raw.decode())
        cache.put(url, 'unrelated synthetic private output', provenance=bound)
        assert cache.get(url, request_url=url) is None
        cache.put(url, raw.decode(), provenance=bound)
        assert cache.get(url, request_url=url) == raw.decode()


def test_omitted_redirect_cannot_be_hidden_by_mutating_response_history(source):
    from tofu_search.fetch.cache import capture_fetch_cache

    config, _ = source
    seen = []
    start = 'https://cycle.example/start'
    intermediate = 'https://cycle.example/intermediate'
    final = 'https://cycle.example/final'
    def transport(_adapter, _wire_send, request, **_kwargs):
        seen.append(request.url)
        response = requests.Response()
        response.request, response.url = request, request.url
        response.headers['Cache-Control'] = 'public'
        response._content = b''
        if len(seen) == 1:
            response.status_code, response.headers['Location'] = 302, intermediate
        elif len(seen) == 2:
            response.status_code, response.headers['Location'] = 302, start
            response.headers['Cache-Control'] = 'no-store'
        elif len(seen) == 3:
            response.status_code, response.headers['Location'] = 302, final
        else:
            response.status_code = 200
            response._content = b'public result'
            response.headers['Content-Type'] = 'text/plain'
        response.headers['Content-Length'] = str(len(response._content))
        response._content_consumed = True
        return response
    config = replace(config, requests_transport=transport)
    with bind_call_config(config), capture_fetch_cache(start, start) as capture:
        response, _ = http.do_request(start, 5)
        assert capture.certify(response) is None
        response.history[1].status_code = 200
        response.history = response.history[-1:]
        assert capture.certify(response) is None
    assert seen == [start, intermediate, start, final]


def test_origin_freshness_can_shorten_but_not_extend_existing_cache(source, monkeypatch):
    from types import SimpleNamespace
    from tofu_search.fetch import cache as cache_owner

    config, sends = source
    url = 'https://blocked.example/final'
    now = [1000000.0]
    monkeypatch.setattr(cache_owner, 'time', SimpleNamespace(time=lambda: now[0]))
    original = config.requests_transport
    def transport(adapter, wire_send, request, **kwargs):
        response = original(adapter, wire_send, request, **kwargs)
        response.headers['Cache-Control'] = 'public, max-age=2'
        return response
    config = replace(config, requests_transport=transport)
    first, _ = _read(config, url)
    assert first and _read(config, url)[0] == first and sends == [url]
    now[0] += 3
    assert _read(config, url)[0] == first and sends == [url, url]


def test_fresh_and_cached_preview_both_report_truncation(source):
    config, sends = source
    url = 'https://blocked.example/final'
    first, first_diag = _read(config, url, limit=15)
    second, second_diag = _read(config, url, limit=15)
    assert first == second and first.endswith('\n[…truncated]')
    assert first_diag['truncated'] is True and second_diag['truncated'] is True
    assert sends == [url]


def test_invalid_cache_freshness_evidence_does_not_break_the_fetch(source):
    config, sends = source
    url = 'https://blocked.example/final'
    original = config.requests_transport
    def transport(adapter, wire_send, request, **kwargs):
        response = original(adapter, wire_send, request, **kwargs)
        response.headers['Age'] = object()
        return response
    config = replace(config, requests_transport=transport)
    first, _ = _read(config, url)
    second, _ = _read(config, url)
    assert first and second == first and sends == [url, url]


def test_malformed_call_policy_fails_closed_before_wire(source):
    config, sends = source
    result, diag = _read(replace(config, skip_domains='blockedexample'),
                         'https://start.example/start')
    assert result is None and diag['reason'] == 'skip_domain'
    assert sends == []


def test_declared_public_range_head_can_be_reused_without_claiming_full_page(source):
    config, sends = source
    url = 'https://start.example/date'
    original = config.requests_transport
    def transport(adapter, wire_send, request, **kwargs):
        response = original(adapter, wire_send, request, **kwargs)
        if request.url == 'https://blocked.example/date':
            response.status_code = 206
            size = len(response.content)
            response.headers['Content-Range'] = f'bytes 0-{size - 1}/{size + 20}'
            response.headers['Content-Length'] = str(size)
        return response
    config = replace(config, requests_transport=transport)
    with bind_call_config(config):
        assert core.get_publish_date_from_url(url) == '2024-04-03'
        assert core.get_publish_date_from_url(url) == '2024-04-03'
    assert sends == [url, 'https://blocked.example/date']
    with bind_call_config(replace(config, skip_domains={'blocked.example'})):
        assert core.get_publish_date_from_url(url) == ''
    assert sends == [url, 'https://blocked.example/date', url]


@pytest.mark.parametrize('content_range,length', [
    ('bytes 1-9/20', '9'),
    ('bytes 0-9/9', '10'),
    ('bytes 0-20480/20481', '20481'),
    ('bytes 0-9/20', '9'),
    ('bytes 0-9/20', '10'),  # coherent headers but a different observed body length
    ('bytes 0-9/*', '10'),
])
def test_unproven_206_head_interval_is_never_cached(source, content_range, length):
    config, sends = source
    url = 'https://start.example/date'
    original = config.requests_transport
    def transport(adapter, wire_send, request, **kwargs):
        response = original(adapter, wire_send, request, **kwargs)
        if request.url == 'https://blocked.example/date':
            response.status_code = 206
            response.headers['Content-Range'] = content_range
            response.headers['Content-Length'] = length
        return response
    config = replace(config, requests_transport=transport)
    with bind_call_config(config):
        assert core.get_publish_date_from_url(url) == '2024-04-03'
        assert core.get_publish_date_from_url(url) == '2024-04-03'
    assert sends == [url, 'https://blocked.example/date'] * 2


def test_public_query_page_remains_readable_but_never_shared(source):
    config, sends = source
    url = 'https://query.example/list?page=1'
    def transport(_adapter, _wire_send, request, **_kwargs):
        sends.append(request.url)
        response = requests.Response()
        response.request, response.url, response.status_code = request, request.url, 200
        response.headers.update({'Content-Type': 'application/json', 'Cache-Control': 'public'})
        response._content = b'{"content":"ordinary public paginated source remains accessible"}'
        response.headers['Content-Length'] = str(len(response._content))
        response._content_consumed = True
        return response
    config = replace(config, requests_transport=transport)
    first, _ = _read(config, url)
    second, _ = _read(config, url)
    assert first == second and 'ordinary public paginated' in first
    assert sends == [url, url], 'even benign query values have no authority proof'


def test_signed_query_revocation_is_not_masked_by_public_cache(source):
    config, sends = source
    url = 'https://query.example/document?signature=synthetic'
    state = {'permitted': True}
    def transport(_adapter, _wire_send, request, **_kwargs):
        sends.append(request.url)
        response = requests.Response()
        response.request, response.url = request, request.url
        response.status_code = 200 if state['permitted'] else 403
        response.headers.update({'Content-Type': 'application/json', 'Cache-Control': 'public'})
        response._content = b'{"private":"synthetic owner A document"}' if state['permitted'] else b'forbidden'
        response.headers['Content-Length'] = str(len(response._content))
        response._content_consumed = True
        return response
    config = replace(config, requests_transport=transport)
    first, _ = _read(config, url)
    assert 'owner A document' in first
    state['permitted'] = False
    second, diag = _read(config, url)
    assert second is None and diag['reason'] == 'http_403'
    assert sends == [url, url]


def test_query_url_cannot_replay_another_owner_even_if_declared_public(source):
    config, sends = source
    url = 'https://query.example/document?page=1'
    state = {'owner': 'A'}
    def transport(_adapter, _wire_send, request, **_kwargs):
        sends.append(request.url)
        response = requests.Response()
        response.request, response.url, response.status_code = request, request.url, 200
        response.headers.update({'Content-Type': 'application/json', 'Cache-Control': 'public'})
        response._content = ('{"private":"synthetic owner ' + state['owner'] + ' document"}').encode()
        response.headers['Content-Length'] = str(len(response._content))
        response._content_consumed = True
        return response
    config = replace(config, requests_transport=transport)
    first, _ = _read(config, url)
    state['owner'] = 'B'
    second, _ = _read(config, url)
    assert 'owner A document' in first and 'owner B document' in second
    assert 'owner A document' not in second and sends == [url, url]


def test_query_in_intermediate_redirect_prevents_preview_reuse(source):
    config, sends = source
    start = 'https://query.example/start'
    middle = 'https://query.example/redirect?proof=synthetic'
    final = 'https://query.example/final'
    def transport(_adapter, _wire_send, request, **_kwargs):
        sends.append(request.url)
        response = requests.Response()
        response.request, response.url = request, request.url
        response.headers['Cache-Control'] = 'public'
        response._content = b''
        if request.url == start:
            response.status_code, response.headers['Location'] = 302, middle
        elif request.url == middle:
            response.status_code, response.headers['Location'] = 302, final
        else:
            response.status_code = 200
            response.headers['Content-Type'] = 'application/json'
            response._content = b'{"content":"ordinary final source behind a capability"}'
        response.headers['Content-Length'] = str(len(response._content))
        response._content_consumed = True
        return response
    config = replace(config, requests_transport=transport)
    first, _ = _read(config, start)
    assert first and _read(config, start)[0] == first
    assert sends == [start, middle, final] * 2


def test_query_bearing_gitlab_alias_cannot_reuse_queryless_cache_entry(source):
    config, sends = source
    blob = 'https://gitlab.example/g/r/-/blob/main/file.json'
    raw = 'https://gitlab.example/g/r/-/raw/main/file.json'
    first, _ = _read(config, blob)
    assert first and _read(config, blob)[0] == first and sends == [raw]
    assert _read(config, blob + '?page=1')[0] == first
    assert sends == [raw, raw], 'the original query cannot be erased to obtain a hit'
    assert _read(config, blob)[0] == first and sends == [raw, raw]
