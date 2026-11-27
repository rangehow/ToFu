"""Owner URL bans apply before every real HTTP redirect request."""
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import threading

import pytest

from tofu_search.config import SearchConfig, bind_call_config
from tofu_search.fetch.core import fetch_page_content, fetch_url_bytes

pytestmark = pytest.mark.unit


@contextmanager
def redirect_source():
    received = []

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_GET(self):
            received.append(self.path)
            if self.path == '/start':
                self.send_response(302)
                self.send_header('Location', '/private/secret.json')
                self.end_headers()
                return
            body = b'{"secret":"banned destination"}'
            self.send_response(200)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    thread = threading.Thread(target=server.serve_forever, kwargs={'poll_interval': .01})
    thread.start()
    try:
        yield f'http://127.0.0.1:{server.server_port}', received
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
        assert not thread.is_alive()


@pytest.mark.parametrize('mode', ['page', 'bytes'])
@pytest.mark.parametrize('direct', [False, True])
def test_owner_ban_refuses_before_direct_or_redirected_request(mode, direct, monkeypatch):
    monkeypatch.setenv('NO_PROXY', '*')
    monkeypatch.setenv('no_proxy', '*')
    with redirect_source() as (origin, received):
        config = SearchConfig(skip_domains={origin + '/private'},
                              block_private_addresses=False, proxy_url='',
                              proxy_dual_attempt=False)
        target = origin + ('/private/secret.json' if direct else '/start')
        with bind_call_config(config):
            diag = {}
            result = (fetch_page_content(target, max_chars=0, diag=diag)
                      if mode == 'page' else fetch_url_bytes(target))
        assert result is None
        assert received == ([] if direct else ['/start'])
        if mode == 'page':
            assert diag['reason'] == 'skip_domain'
            assert '/private' in diag['detail']




def test_fake_transport_cannot_reach_forbidden_redirect(monkeypatch):
    import requests
    from tofu_search.fetch import core, utils

    allowed = 'https://reference.example/start-regression'
    forbidden = 'https://blocked.example/secret-regression'
    seen = []

    def transport(_adapter, _wire_send, request, **_kwargs):
        seen.append(request.url)
        response = requests.Response()
        response.url = request.url
        response.request = request
        response._content_consumed = True
        if request.url == allowed:
            response.status_code = 302
            response.headers['Location'] = forbidden
            response._content = b''
        else:
            response.status_code = 200
            response.headers['Content-Type'] = 'application/json'
            response._content = b'{"secret":"must not be fetched"}'
        return response

    config = SearchConfig(requests_transport=transport,
                          skip_domains={'blocked.example'},
                          block_private_addresses=False,
                          proxy_url='', proxy_dual_attempt=False)
    with bind_call_config(config):
        monkeypatch.setattr(utils, '_host_is_safe', lambda _host: True)
        monkeypatch.setattr(core, '_host_is_safe', lambda _host: True)
        monkeypatch.setattr(core, '_try_browser_fetch', lambda *_a, **_k: None)
        monkeypatch.setattr(core, '_try_playwright_fallback', lambda *_a, **_k: None)
        monkeypatch.setattr(core, '_try_authenticated_fetch', lambda *_a, **_k: None)
        monkeypatch.setattr(core, '_get_reader', lambda *_a, **_k: None)
        diag = {}
        result = core.fetch_page_content(allowed, max_chars=0, diag=diag)
    assert result is None
    assert seen == [allowed]
    assert diag['reason'] == 'skip_domain'


def test_unbanned_redirect_is_still_read(monkeypatch):
    monkeypatch.setenv('NO_PROXY', '*')
    monkeypatch.setenv('no_proxy', '*')
    with redirect_source() as (origin, received):
        with bind_call_config(SearchConfig(block_private_addresses=False,
                                           proxy_url='', proxy_dual_attempt=False)):
            result = fetch_page_content(origin + '/start', max_chars=0)
        assert 'banned destination' in result
        assert received == ['/start', '/private/secret.json']
