"""Canonical operator bans at the original URL and prepared request boundary.

All destinations are synthetic; the configured Requests transport records a
prepared request and returns an in-memory response, never opening a socket.
"""
import pytest
import requests

from tofu_search.config import SearchConfig, bind_call_config
from tofu_search.fetch import core, utils
from tofu_search.generated_url_blocklist import blocked_url

pytestmark = pytest.mark.unit


# A shared set of input/entry pairs exercises both preflight and what Requests
# actually sends; neither spelling is permitted to escape an operator ban.
BANNED = [
    ('münich.example', 'https://xn--mnich-kva.example/doc'),
    ('xn--mnich-kva.example', 'https://münich.example/doc'),
    ('faß.example', 'https://xn--fa-hia.example/doc'),
    ('example.test/private', 'https://example.test/%70rivate/doc'),
    ('example.test/私密', 'https://example.test/私密/doc'),
    ('example.test/private', 'https://example.test/public/../private/doc'),
    ('example.test/private', 'https://example.test/public/%2e%2e/private/doc'),
    ('example.test:443/private', 'https://example.test/private/doc'),
    ('example.test:80/private', 'http://example.test/private/doc'),
    ('[2001:db8::1]/private', 'https://[2001:db8:0:0:0:0:0:1]/private'),
    ('[2001:db8::1]:443/private', 'https://[2001:db8::1]/private'),
    ('example.test/*/private', 'https://example.test/user/%70rivate/doc'),
    ('example.test/**/private', 'https://example.test/a/b/%70rivate/doc'),
]


@pytest.mark.parametrize('entry,url', BANNED)
def test_banned_before_and_after_requests_preparation(entry, url):
    wire_url = requests.Request('GET', url).prepare().url
    assert blocked_url(url, [entry]) == entry
    assert blocked_url(wire_url, [entry]) == entry


@pytest.mark.parametrize('entry,url', [
    ('example.test', 'https://example.test.evil.test/private'),
    ('example.test', 'https://notexample.test/private'),
    ('www.example.test', 'https://example.test/private'),
    ('example.test:443/private', 'http://example.test/private'),
    ('example.test:8443/private', 'https://example.test/private'),
    ('example.test/private', 'https://example.test/public?q=/private'),
    ('example.test/*/private', 'https://example.test/a/b/private'),
    ('[2001:db8::1]', 'https://[2001:db8::2]/private'),
])
def test_legitimate_nonmatches_stay_allowed(entry, url):
    assert blocked_url(url, [entry]) is None
    assert blocked_url(requests.Request('GET', url).prepare().url, [entry]) is None


def test_empty_policy_stays_permissive():
    assert blocked_url('https://münich.example/私密', []) is None


def test_request_count_never_includes_a_blocked_wire_url(monkeypatch):
    seen = []

    def transport(_adapter, _wire_send, request, **_kwargs):
        seen.append(request.url)
        response = requests.Response()
        response.status_code = 200
        response.url = request.url
        response.request = request
        response.headers['Content-Type'] = 'application/json'
        response._content = b'{"body":"synthetic data"}'
        response._content_consumed = True
        return response

    monkeypatch.setattr(utils, '_host_is_safe', lambda _host: True)
    monkeypatch.setattr(core, '_host_is_safe', lambda _host: True)
    monkeypatch.setattr(core, '_try_browser_fetch', lambda *_a, **_k: None)
    monkeypatch.setattr(core, '_try_playwright_fallback', lambda *_a, **_k: None)
    monkeypatch.setattr(core, '_try_authenticated_fetch', lambda *_a, **_k: None)
    monkeypatch.setattr(core, '_get_reader', lambda *_a, **_k: None)
    for entry, url in BANNED:
        cfg = SearchConfig(requests_transport=transport, skip_domains={entry},
                           block_private_addresses=False, proxy_url='',
                           proxy_dual_attempt=False)
        with bind_call_config(cfg):
            core.fetch_page_content(url, max_chars=0, diag={})
    print('blocked-wire-requests:', len(seen), 'of', len(BANNED), seen)
    assert seen == []


@pytest.mark.parametrize('url', [
    'https://example.test/%FF/private',  # invalid UTF-8 cannot be safely compared
    'https://example.test\\@other.test/private',  # WHATWG authority differs
    'https://0x7f000001/private',  # legacy numeric IPv4 differs across parsers
    'https://☃.example/private',  # Requests' IDNA cannot represent this host
])
def test_ambiguous_destination_fails_closed_with_reason(url):
    assert blocked_url(url, ['example.test']).startswith('indeterminate URL policy:')


def test_percent_literal_is_not_needlessly_rejected():
    assert blocked_url('https://example.test/100%25', ['example.test/private']) is None


def test_encoded_stars_remain_literal_not_glob_operators():
    entry = 'example.test/*/star%2A'
    assert blocked_url('https://example.test/user/star%2A', [entry]) == entry
    assert blocked_url('https://example.test/user/starfish', [entry]) is None


def test_encoded_slash_and_repeated_encoding_are_conservative():
    entry = 'example.test/private/path'
    assert blocked_url('https://example.test/private%2Fpath', [entry]) == entry
    assert blocked_url('https://example.test/private%252Fpath', [entry]) == entry


def test_whatwg_normalized_request_is_also_checked():
    import json
    import shutil
    import subprocess

    node = shutil.which('node')
    if not node:
        pytest.skip('WHATWG URL parser not installed')
    cases = [
        ('münich.example/私密', 'https://münich.example/私密'),
        ('example.test:443/private', 'https://example.test:443/private'),
        ('example.test/private', 'https://example.test/a/%2e%2e/private'),
        ('[2001:db8::1]/private', 'https://[2001:db8:0:0:0:0:0:1]/private'),
    ]
    urls = [url for _, url in cases]
    result = subprocess.run([node, '-e',
                             'console.log(JSON.stringify(JSON.parse(process.argv[1]).map(x => new URL(x).href)))',
                             json.dumps(urls)], check=True, capture_output=True, text=True)
    prepared = json.loads(result.stdout)
    for (entry, raw), actual in zip(cases, prepared, strict=True):
        assert blocked_url(raw, [entry]) == entry
        assert blocked_url(actual, [entry]) == entry


def test_call_scoped_owners_do_not_share_bans(monkeypatch):
    import threading
    from concurrent.futures import ThreadPoolExecutor

    barrier = threading.Barrier(2)
    seen = []
    url = 'https://isolation.example/private/owner-doc.json'
    def transport(_adapter, _wire_send, request, **_kwargs):
        seen.append(request.url)
        response = requests.Response()
        response.status_code = 200
        response.url = request.url
        response.request = request
        response.headers['Content-Type'] = 'application/json'
        response._content = b'{"evidence":"allowed owner"}'
        response._content_consumed = True
        return response

    monkeypatch.setattr(utils, '_host_is_safe', lambda _host: True)
    monkeypatch.setattr(core, '_host_is_safe', lambda _host: True)
    monkeypatch.setattr(core, '_get_reader', lambda *_a, **_k: None)
    monkeypatch.setattr(core, '_try_browser_fetch', lambda *_a, **_k: None)
    monkeypatch.setattr(core, '_try_playwright_fallback', lambda *_a, **_k: None)
    monkeypatch.setattr(core, '_try_authenticated_fetch', lambda *_a, **_k: None)

    def run(bans):
        cfg = SearchConfig(requests_transport=transport, skip_domains=bans,
                           block_private_addresses=False, proxy_url='',
                           proxy_dual_attempt=False)
        diag = {}
        with bind_call_config(cfg):
            barrier.wait()
            value = core.fetch_page_content(url, max_chars=0, diag=diag)
        return value, diag

    with ThreadPoolExecutor(max_workers=2) as pool:
        blocked = pool.submit(run, {'isolation.example/private'})
        allowed = pool.submit(run, set())
        blocked_value, blocked_diag = blocked.result()
        allowed_value, _ = allowed.result()
    assert blocked_value is None and blocked_diag['reason'] == 'skip_domain'
    assert 'allowed owner' in allowed_value
    assert seen == [url]


def test_query_fragment_and_case_do_not_change_rule_matching():
    assert blocked_url('https://example.test/PRIVATE-more?q=\\ignored#ignored',
                       ['example.test/private']) == 'example.test/private'
    assert blocked_url('https://example.test/public?q=\\private#private',
                       ['example.test/private']) is None


@pytest.mark.parametrize('entry,start,location', [
    ('münich.example', 'https://redirect.example/start', '//xn--mnich-kva.example/secret'),
    ('example.test:443/private', 'https://example.test/start', '/private/secret'),
    ('[2001:db8::1]:443/private', 'https://[2001:db8::1]/start', '/private/secret'),
])
def test_each_relative_redirect_is_checked_before_prepared_send(monkeypatch, entry, start, location):
    seen = []
    def transport(_adapter, _wire_send, request, **_kwargs):
        seen.append(request.url)
        response = requests.Response()
        response.url = request.url
        response.request = request
        response.status_code = 302
        response.headers['Location'] = location
        response._content = b''
        response._content_consumed = True
        return response

    monkeypatch.setattr(utils, '_host_is_safe', lambda _host: True)
    monkeypatch.setattr(core, '_host_is_safe', lambda _host: True)
    monkeypatch.setattr(core, '_get_reader', lambda *_a, **_k: None)
    monkeypatch.setattr(core, '_try_browser_fetch', lambda *_a, **_k: None)
    monkeypatch.setattr(core, '_try_playwright_fallback', lambda *_a, **_k: None)
    monkeypatch.setattr(core, '_try_authenticated_fetch', lambda *_a, **_k: None)
    cfg = SearchConfig(requests_transport=transport, skip_domains={entry},
                       block_private_addresses=False, proxy_url='',
                       proxy_dual_attempt=False)
    with bind_call_config(cfg):
        diag = {}
        assert core.fetch_page_content(start, max_chars=0, diag=diag) is None
    assert diag['reason'] == 'skip_domain'
    assert seen == [start]


def test_indeterminate_prepared_request_never_reaches_transport():
    seen = []
    def transport(_adapter, _wire_send, request, **_kwargs):
        seen.append(request.url)
        pytest.fail('indeterminate URL reached the transport')

    cfg = SearchConfig(requests_transport=transport, skip_domains={'example.test/private'},
                       block_private_addresses=False)
    with bind_call_config(cfg):
        adapter = utils._SSRFGuardAdapter()
        try:
            request = requests.Request('GET', 'https://example.test/%FF').prepare()
            with pytest.raises(utils.FetchDomainBlocked, match='indeterminate URL policy'):
                adapter.send(request)
        finally:
            adapter.close()
    assert seen == []


def test_idna_dot_equivalent_including_trailing_separator():
    entry = 'münich.example'
    assert blocked_url('https://münich。example。/doc', [entry]) == entry
    assert blocked_url('https://münich。other。/doc', [entry]) is None
