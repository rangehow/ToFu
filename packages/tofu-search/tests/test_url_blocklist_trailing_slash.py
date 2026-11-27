"""Explicit slash boundaries for the shared URL-ban authority.

The tests compare the original URL and the actual Requests-prepared form.
No network or DNS is used. The generated package derives from the host owner.
"""
import pytest
import requests

from tofu_search.generated_url_blocklist import blocked_url

pytestmark = pytest.mark.unit


@pytest.mark.parametrize(('entry', 'url', 'blocked'), [
    ('audit.example.test/restricted/', 'https://audit.example.test/restricted/', True),
    ('audit.example.test/restricted/', 'https://audit.example.test/restricted/data', True),
    ('audit.example.test/restricted/', 'https://audit.example.test/restricted', False),
    ('audit.example.test/restricted/', 'https://audit.example.test/restrictedness/data', False),
    ('audit.example.test/restricted/', 'https://audit.example.test/restricted-more', False),
    ('audit.example.test/restricted/', 'https://audit.example.test/restricted%2Fdata', True),
    ('audit.example.test/restricted/', 'https://audit.example.test/restricted%252Fdata', True),
    ('audit.example.test/restricted%2F', 'https://audit.example.test/restricted/data', True),
    ('audit.example.test/restricted%252F', 'https://audit.example.test/restricted/data', True),
    ('audit.example.test/restricted%2F', 'https://audit.example.test/restrictedness/data', False),
    ('audit.example.test/restricted%2F', 'https://audit.example.test/restricted', False),
    ('audit.example.test/restricted/', 'https://audit.example.test/x/../restricted/data', True),
    ('audit.example.test/restricted/', 'https://audit.example.test/x/%2e%2e/restricted/data', True),
    ('audit.example.test/restricted/', 'https://audit.example.test/restrictedness/../restricted/data', True),
    ('audit.example.test/restricted/', 'https://audit.example.test/restrictedness/../public', False),
    ('audit.example.test/restricted/', 'https://audit.example.test/RESTRICTED/data?q=ok', True),
    ('audit.example.test/restricted/', 'https://audit.example.test/restrictedness?q=/restricted/data', False),
    # A rule without the separator remains the original byte-prefix contract.
    ('audit.example.test/restricted', 'https://audit.example.test/restricted-more', True),
    ('audit.example.test/restricted', 'https://audit.example.test/restrictedness/data', True),
    # A root slash is still a host-wide rule; repeated slashes remain explicit.
    ('audit.example.test/', 'https://audit.example.test/', True),
    ('audit.example.test/', 'https://audit.example.test/any', True),
    ('audit.example.test//', 'https://audit.example.test//any', True),
    ('audit.example.test//', 'https://audit.example.test/any', False),
    ('audit.example.test/restricted//', 'https://audit.example.test/restricted//data', True),
    ('audit.example.test/restricted//', 'https://audit.example.test/restricted/data', True),
    ('audit.example.test/restricted//', 'https://audit.example.test/restrictedness/data', False),
    # Dot normalization can produce a root-only wildcard prefix even when no
    # terminal slash was configured. Do not widen that legacy wildcard rule.
    ('audit.example.test/*/..', 'https://audit.example.test/', True),
    ('audit.example.test/*/..', 'https://audit.example.test/else', False),
    ('audit.example.test//*/..', 'https://audit.example.test//else', False),
    # A wildcard's terminal slash also requires a delimiter, not an empty
    # segment after it: children still match, but the slashless path does not.
    ('audit.example.test/**/restricted/', 'https://audit.example.test/restricted/data', True),
    ('audit.example.test/**/restricted/', 'https://audit.example.test/a/b/restricted/data', True),
    ('audit.example.test/**/restricted/', 'https://audit.example.test/restricted', False),
    ('audit.example.test/**/restricted/', 'https://audit.example.test/a/restrictedness/data', False),
    ('audit.example.test/**/restricted/', 'https://audit.example.test/a/restricted%2Fdata', True),
    ('audit.example.test/**/restricted%2F', 'https://audit.example.test/a/restricted/data', True),
    ('audit.example.test/**/restricted%252F', 'https://audit.example.test/a/restricted/data', True),
    ('audit.example.test/base/**/', 'https://audit.example.test/base', False),
    ('audit.example.test/base/**/', 'https://audit.example.test/base/', True),
    ('audit.example.test/base/**/', 'https://audit.example.test/base/child', True),
    ('audit.example.test/*/restricted/', 'https://audit.example.test/a/restricted/data', True),
    ('audit.example.test/*/restricted/', 'https://audit.example.test/a/restricted', False),
    ('audit.example.test/*/restricted/', 'https://audit.example.test/a/b/restricted/data', False),
    # IDNA, explicit default port, and a Unicode path must retain the boundary.
    ('münich.example:443/私密/', 'https://xn--mnich-kva.example/私密/data', True),
    ('münich.example:443/私密/', 'https://münich.example/私密-more/data', False),
    ('münich.example:443/私密/', 'http://münich.example/私密/data', False),
])
def test_slash_boundary_before_and_after_preparation(entry, url, blocked):
    prepared = requests.Request('GET', url).prepare().url
    for representation in (url, prepared):
        assert bool(blocked_url(representation, [entry])) is blocked


@pytest.mark.parametrize('url', [
    'https://audit.example.test/%FF',
    'https://audit.example.test\\@other.test/restricted/data',
    'https://audit.example.test:bad/restricted/data',
])
def test_unparseable_url_remains_fail_closed(url):
    assert blocked_url(url, ['audit.example.test/restricted/']).startswith('indeterminate URL policy:')


def test_encoded_star_remains_literal_with_terminal_slash():
    entry = 'audit.example.test/*/star%2A/'
    assert blocked_url('https://audit.example.test/u/star%2A/data', [entry]) == entry
    assert blocked_url('https://audit.example.test/u/starfish/data', [entry]) is None
    assert blocked_url('https://audit.example.test/u/star%2A', [entry]) is None


@pytest.mark.parametrize(('location', 'followed'), [
    ('/restrictedness/data', True),
    ('/restricted', True),
    ('/restricted/data', False),
    ('/restricted%2Fdata', False),
    ('/restricted%252Fdata', False),
    ('/x/%2e%2e/restricted/data', False),
])
def test_relative_redirect_is_admitted_per_prepared_target(monkeypatch, location, followed):
    import socket

    from tofu_search.config import SearchConfig, bind_call_config
    from tofu_search.fetch import core, utils

    class ForbiddenSocket(socket.socket):
        def __init__(self, *args, **kwargs):
            pytest.fail('a real socket was attempted')

    def forbid_dns(*_args, **_kwargs):
        pytest.fail('DNS or a real connection was attempted')

    monkeypatch.setattr(socket, 'socket', ForbiddenSocket)
    monkeypatch.setattr(socket, 'getaddrinfo', forbid_dns)
    monkeypatch.setattr(socket, 'create_connection', forbid_dns)
    seen = []
    start = 'https://audit.example.test/go'
    def transport(_adapter, _wire_send, request, **_kwargs):
        seen.append(request.url)
        response = requests.Response()
        response.url = request.url
        response.request = request
        response._content_consumed = True
        if request.url == start:
            response.status_code = 302
            response.headers['Location'] = location
            response._content = b''
        else:
            response.status_code = 200
            response.headers['Content-Type'] = 'application/json'
            response._content = b'{"body":"synthetic redirect target"}'
        return response

    monkeypatch.setattr(utils, '_host_is_safe', lambda _host: True)
    monkeypatch.setattr(core, '_host_is_safe', lambda _host: True)
    monkeypatch.setattr(core, '_get_reader', lambda *_a, **_k: None)
    monkeypatch.setattr(core, '_try_browser_fetch', lambda *_a, **_k: None)
    monkeypatch.setattr(core, '_try_playwright_fallback', lambda *_a, **_k: None)
    monkeypatch.setattr(core, '_try_authenticated_fetch', lambda *_a, **_k: None)
    config = SearchConfig(requests_transport=transport,
                          skip_domains={'audit.example.test/restricted/'},
                          block_private_addresses=False, proxy_url='',
                          proxy_dual_attempt=False)
    with bind_call_config(config):
        diag = {}
        body = core.fetch_page_content(start, max_chars=0, diag=diag)
    assert seen[0] == start
    if followed:
        assert len(seen) == 2
        assert 'synthetic redirect target' in body
    else:
        assert seen == [start]
        assert body is None and diag['reason'] == 'skip_domain'


def test_slashless_url_redirecting_into_banned_directory_stops_before_second_send(monkeypatch):
    import socket

    from tofu_search.config import SearchConfig, bind_call_config
    from tofu_search.fetch import core, utils

    class ForbiddenSocket(socket.socket):
        def __init__(self, *args, **kwargs):
            pytest.fail('a real socket was attempted')
    monkeypatch.setattr(socket, 'socket', ForbiddenSocket)
    monkeypatch.setattr(socket, 'getaddrinfo', lambda *_a, **_k: pytest.fail('DNS attempted'))
    monkeypatch.setattr(socket, 'create_connection', lambda *_a, **_k: pytest.fail('network attempted'))
    seen = []
    start = 'https://audit.example.test/restricted'
    def transport(_adapter, _wire_send, request, **_kwargs):
        seen.append(request.url)
        response = requests.Response()
        response.url = request.url
        response.request = request
        response.status_code = 302
        response.headers['Location'] = '/restricted/'
        response._content = b''
        response._content_consumed = True
        return response

    monkeypatch.setattr(utils, '_host_is_safe', lambda _host: True)
    monkeypatch.setattr(core, '_host_is_safe', lambda _host: True)
    monkeypatch.setattr(core, '_get_reader', lambda *_a, **_k: None)
    monkeypatch.setattr(core, '_try_browser_fetch', lambda *_a, **_k: None)
    monkeypatch.setattr(core, '_try_playwright_fallback', lambda *_a, **_k: None)
    monkeypatch.setattr(core, '_try_authenticated_fetch', lambda *_a, **_k: None)
    cfg = SearchConfig(requests_transport=transport,
                       skip_domains={'audit.example.test/restricted/'},
                       block_private_addresses=False, proxy_url='',
                       proxy_dual_attempt=False)
    with bind_call_config(cfg):
        diag = {}
        assert core.fetch_page_content(start, max_chars=0, diag=diag) is None
    assert seen == [start]
    assert diag['reason'] == 'skip_domain'
