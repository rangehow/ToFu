"""Isolated Chromium/loopback proof for server-side page-preview policy.

Run explicitly with ``pytest -m visual``. The browser has a fresh ephemeral
profile and host DNS disabled; every reachable page is served by this test.
"""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import threading
from urllib.parse import urlsplit

import pytest

import lib
import lib.browser.preview as preview
from lib.tools.result_envelope import tool_result_error

pytestmark = pytest.mark.visual


@pytest.fixture
def loopback_site():
    requests = []
    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            path = urlsplit(self.path).path
            requests.append(path)
            if path == '/redirect':
                self.send_response(302)
                self.send_header('Location', '/ban/redirect')
                self.end_headers()
                return
            pages = {
                '/resource': '<title>resource</title><img src="/ban/image">',
                '/worker': '''<title>worker</title><script>
                  navigator.serviceWorker.register('/sw.js');
                </script>''',
                '/sw.js': '''self.addEventListener('install', e => {
                  e.waitUntil(fetch('/ban/serviceworker').then(() => self.skipWaiting()));
                });''',
            }
            content = pages.get(path, '<title>served</title><p>owned loopback</p>')
            body = content.encode()
            self.send_response(200)
            self.send_header('Content-Type', 'application/javascript' if path == '/sw.js' else 'text/html')
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        def log_message(self, *_args):
            pass
    server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield f'http://127.0.0.1:{server.server_port}', requests
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


@pytest.fixture
def isolated_pool(monkeypatch):
    import tofu_search
    from tofu_search.fetch.playwright_pool import PlaywrightPool
    pool = PlaywrightPool()
    original_args = pool._launch_args
    monkeypatch.setattr(pool, '_launch_args', lambda: original_args() + [
        '--disable-background-networking',
        '--no-proxy-server',
        '--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE localhost, EXCLUDE 127.0.0.1',
    ])
    monkeypatch.setattr(tofu_search, 'get_playwright_pool', lambda: pool)
    monkeypatch.setattr(preview, '_registered', False)
    try:
        yield pool
    finally:
        pool.shutdown()


def test_nonempty_ban_refuses_before_url_or_file_network_and_empty_ban_works(
        monkeypatch, isolated_pool, loopback_site, tmp_path):
    from tofu_search import SearchConfig
    from tofu_search.config import bind_call_config

    base, requests = loopback_site
    ban = urlsplit(base).netloc + '/ban'
    (tmp_path / 'popup.html').write_text(
        '<title>file</title><script>window.open(' + json.dumps(base + '/ban/popup')
        + ')</script><img src="' + base + '/ban/file-image">')
    (tmp_path / 'local.html').write_text('<title>local only</title><h1>offline</h1>')
    cases = [
        ('direct', {'url': base + '/ban/direct'}),
        ('redirect', {'url': base + '/redirect'}),
        ('resource', {'url': base + '/resource'}),
        ('serviceworker', {'url': base + '/worker'}),
        ('path', {'project_path': str(tmp_path), 'path': 'popup.html'}),
    ]
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', {ban})
    observed = {}
    with bind_call_config(SearchConfig(skip_domains={ban})):
        for name, args in cases:
            start = len(requests)
            result = preview.render_page_preview(**args, wait_ms=1200)
            observed[name] = (result, list(requests[start:]))
        start = len(requests)
        local = preview.render_page_preview(project_path=str(tmp_path), path='local.html', wait_ms=0)
        local_requests = list(requests[start:])
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', set())
    with bind_call_config(SearchConfig(skip_domains=set())):
        start = len(requests)
        control = preview.render_page_preview(url=base + '/empty-control', wait_ms=0)
        observed['empty'] = (control, list(requests[start:]))
        start = len(requests)
        file_control = preview.render_page_preview(project_path=str(tmp_path), path='popup.html', wait_ms=1200)
        observed['empty_path'] = (file_control, list(requests[start:]))
    print('preview loopback request counts:', {
        name: {'total': len(paths), 'banned': sum(p.startswith('/ban') for p in paths), 'paths': paths,
               'report': result.get('_text_fallback', '')[:400] if isinstance(result, dict) else str(result)[:400]}
        for name, (result, paths) in observed.items()})
    for name, (result, paths) in observed.items():
        if name in ('empty', 'empty_path'):
            continue
        error = tool_result_error(result)
        assert error and error.code == 'browser_policy_unenforceable', (name, type(result).__name__, paths)
        assert paths == [], (name, paths)
    assert isinstance(local, dict) and local.get('__screenshot__'), local
    assert local_requests == []
    assert isinstance(control, dict) and control.get('__screenshot__'), control
    assert observed['empty'][1].count('/empty-control') == 1
    assert isinstance(file_control, dict) and file_control.get('__screenshot__')
    assert observed['empty_path'][1].count('/ban/popup') == 1


def test_passive_file_bytes_are_pinned_across_replacement(
        monkeypatch, isolated_pool, loopback_site, tmp_path):
    from tofu_search import SearchConfig
    from tofu_search.config import bind_call_config
    base, requests = loopback_site
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', {urlsplit(base).netloc + '/ban'})
    target = tmp_path / 'index.html'
    target.write_text('<!doctype html><title>pinned safe</title><h1>safe</h1>')
    submit = isolated_pool.submit_task
    def replace_before_submit(kind, payload):
        target.write_text('<title>replaced</title><script>window.open('
                          + json.dumps(base + '/ban/replaced') + ')</script>')
        return submit(kind, payload)
    monkeypatch.setattr(isolated_pool, 'submit_task', replace_before_submit)
    with bind_call_config(SearchConfig(skip_domains=set())):
        result = preview.render_page_preview(project_path=str(tmp_path), path='index.html', wait_ms=100)
    assert isinstance(result, dict) and result.get('__screenshot__'), result
    assert 'Title: pinned safe' in result['_text_fallback']
    assert requests == []


@pytest.mark.parametrize('entry', ['hash#x.html', 'query?x.html', 'percent%20.html', '空 格.html'])
def test_passive_local_special_filenames_are_rendered_from_pinned_bytes(
        monkeypatch, isolated_pool, tmp_path, entry):
    from tofu_search import SearchConfig
    from tofu_search.config import bind_call_config
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', {'never-resolves.invalid'})
    (tmp_path / entry).write_text('<title>special path</title><p>local</p>')
    with bind_call_config(SearchConfig(skip_domains=set())):
        result = preview.render_page_preview(project_path=str(tmp_path), path=entry, wait_ms=0)
    assert isinstance(result, dict) and result.get('__screenshot__'), result
    assert 'Title: special path' in result['_text_fallback']
    assert 'NAVIGATION WARNING' not in result['_text_fallback']


def test_saved_ban_changes_apply_to_next_preview_on_warm_pool(
        monkeypatch, isolated_pool, loopback_site, tmp_path):
    import lib.config_dir
    from tofu_search import SearchConfig
    from tofu_search.config import bind_call_config
    base, requests = loopback_site
    store = tmp_path / 'server_config.json'
    monkeypatch.setattr(lib.config_dir, 'config_path', lambda _name: str(store))
    monkeypatch.setattr(lib, '_SAVED_CONFIG', {'search': {'skip_domains': [], 'skip_domains_schema': 2}})
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', set())
    def save(entries):
        store.write_text(json.dumps({'search': {'skip_domains': entries, 'skip_domains_schema': 2}}))
    with bind_call_config(SearchConfig(skip_domains=set())):
        save([])
        first = preview.render_page_preview(url=base + '/first', wait_ms=0)
        assert first.get('__screenshot__') and requests.count('/first') == 1
        save([urlsplit(base).netloc + '/ban'])
        refused = preview.render_page_preview(url=base + '/second', wait_ms=0)
        assert tool_result_error(refused).code == 'browser_policy_unenforceable'
        assert '/second' not in requests
        save([])
        third = preview.render_page_preview(url=base + '/third', wait_ms=0)
        assert third.get('__screenshot__') and requests.count('/third') == 1
    assert isolated_pool._runtime.snapshot()['active_calls'] == 0
