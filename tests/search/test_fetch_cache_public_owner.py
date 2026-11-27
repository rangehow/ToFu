"""Owner transitions through the real fetch entry, with a guarded fake wire."""
import pytest
import requests

from lib.search.browser_scope import SearchBrowserBinding, current_browser_identity
from tofu_search.config import SearchConfig, bind_call_config
from tofu_search.fetch import core, http, utils

URL = 'https://owner-public.example/article.json'
PUBLIC = 'SYNTHETIC_PUBLIC_VALUE'
PRIVATE = 'SYNTHETIC_PRIVATE_B_VALUE'
pytestmark = pytest.mark.unit


def test_public_cache_reuse_never_replays_a_later_or_revoked_private_view(monkeypatch):
    sends = []
    private_requests = []
    state = {'b_authorized': False}
    public_body = ('{"content":"' + PUBLIC + '"}').encode()

    def transport(_adapter, _wire_send, request, **_kwargs):
        sends.append(request.url)
        response = requests.Response()
        response.request, response.url, response.status_code = request, request.url, 200
        response.headers.update({'Content-Type': 'application/json', 'Cache-Control': 'public',
                                 'Content-Length': str(len(public_body))})
        response._content = public_body
        response._content_consumed = True
        return response

    class Auth:
        def match_source(self, url):
            assert url == URL
            if current_browser_identity().user_id == '202' and state['b_authorized']:
                return {'domain': 'owner-public.example', 'access_strategy': 'cookies_replay',
                        'cookies': [{'name': 'synthetic', 'value': 'b'}]}
            return None

    def authenticated(_url, _source, _max_chars, _timeout):
        private_requests.append(current_browser_identity().user_id)
        return PRIVATE + ' ' + 'authorized synthetic document ' * 4

    config = SearchConfig(requests_transport=transport, block_private_addresses=False,
                          proxy_url='', proxy_dual_attempt=False)
    cache = utils._FetchCache()
    monkeypatch.setattr(core, '_fetch_cache', cache)
    monkeypatch.setattr(http, '_fetch_cache', cache)
    monkeypatch.setattr(core, '_get_reader', lambda _url: None)
    monkeypatch.setattr(core, 'get_auth_source_provider', lambda: Auth())
    monkeypatch.setattr(core, '_try_authenticated_fetch', authenticated)
    monkeypatch.setattr(core, '_try_browser_fetch', lambda *_a, **_kw: None)
    monkeypatch.setattr(core, '_try_playwright_fallback', lambda *_a, **_kw: None)

    def read(owner, device):
        with SearchBrowserBinding(owner, device, '').activate(), bind_call_config(config):
            return core.fetch_page_content(URL, max_chars=1000)

    first = read('101', 'device-a')
    assert PUBLIC in first and sends == [URL]
    assert read('101', 'device-a') == first and sends == [URL]
    state['b_authorized'] = True
    assert PRIVATE in read('202', 'device-b1')
    assert PRIVATE in read('202', 'device-b2')
    assert private_requests == ['202', '202'] and sends == [URL]
    state['b_authorized'] = False
    revoked = read('202', 'device-b2')
    assert PUBLIC in revoked and PRIVATE not in revoked
    assert read('303', 'device-c') == first and sends == [URL]
    assert private_requests == ['202', '202']
