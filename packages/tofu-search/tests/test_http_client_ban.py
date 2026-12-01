"""The shared API/reader HTTP client obeys the operator URL ban.

These callers can target a different host than the URL the model supplied
(for example a DOI URL read through a metadata API). Every request therefore
passes the canonical call-bound + deployment policy before Requests prepares
or sends it. The fake transport proves zero wire attempts for a banned host.
"""
import pytest
import requests

from tofu_search.config import SearchConfig, bind_call_config, configure
from tofu_search.fetch.utils import FetchDomainBlocked
from tofu_search.http_client import _search_http2_get, http_get, http_post

pytestmark = pytest.mark.unit


def _fake_transport(calls):
    def transport(adapter, wire_send, request, **_options):
        calls.append((request.method, request.url))
        response = requests.Response()
        response.status_code = 200
        response.url = request.url
        response.request = request
        response.headers['Content-Type'] = 'text/plain'
        response._content = b'ok'
        response._content_consumed = True
        return response
    return transport


def _config(calls, *, bans=()):
    return SearchConfig(
        skip_domains=set(bans), requests_transport=_fake_transport(calls),
        block_private_addresses=False, proxy_url='', proxy_dual_attempt=False)


def test_get_and_post_refuse_a_banned_api_url_before_transport():
    calls = []
    with bind_call_config(_config(calls, bans={'api.blocked.example'})):
        with pytest.raises(FetchDomainBlocked):
            http_get('https://api.blocked.example/v1/items')
        with pytest.raises(FetchDomainBlocked):
            http_post('https://api.blocked.example/v1/items', json={'q': 'x'})
    assert calls == []


def test_get_and_post_allow_an_unbanned_api_url():
    calls = []
    with bind_call_config(_config(calls)):
        assert http_get('https://api.allowed.example/v1/items').status_code == 200
        assert http_post('https://api.allowed.example/v1/items',
                         json={'q': 'x'}).status_code == 200
    assert calls == [
        ('GET', 'https://api.allowed.example/v1/items'),
        ('POST', 'https://api.allowed.example/v1/items'),
    ]


def test_live_deployment_ban_applies_to_the_reader_transport():
    calls = []
    configure(skip_domains={'api.blocked.example'})
    with bind_call_config(_config(calls)):
        with pytest.raises(FetchDomainBlocked):
            http_get('https://api.blocked.example/v1/items')
    assert calls == []


def test_redirect_to_a_banned_api_url_is_refused_before_the_second_hop():
    calls = []

    def redirect_transport(adapter, wire_send, request, **_options):
        calls.append((request.method, request.url))
        response = requests.Response()
        response.status_code = 302
        response.url = request.url
        response.request = request
        response.headers['Location'] = 'https://api.blocked.example/final'
        response._content = b''
        response._content_consumed = True
        return response

    config = SearchConfig(
        skip_domains={'api.blocked.example'},
        requests_transport=redirect_transport,
        block_private_addresses=False, proxy_url='', proxy_dual_attempt=False)
    with bind_call_config(config), pytest.raises(FetchDomainBlocked):
        http_get('https://api.allowed.example/start')
    assert calls == [('GET', 'https://api.allowed.example/start')]


def test_http2_search_transport_refuses_before_creating_a_client(monkeypatch):
    created = []

    def factory(**_options):
        created.append(True)
        raise AssertionError('a banned search request created an HTTP client')

    config = SearchConfig(skip_domains={'search.blocked.example'},
                          httpx_client_factory=factory, proxy_url='',
                          proxy_dual_attempt=False)
    with bind_call_config(config), pytest.raises(FetchDomainBlocked):
        _search_http2_get(
            'https://search.blocked.example/results', params={},
            headers={}, timeout=5, proxies={}, deadline=10.0)
    assert created == []
