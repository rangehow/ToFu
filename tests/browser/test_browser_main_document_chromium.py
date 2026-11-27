"""Opt-in: the packaged extension observes real Chromium document responses."""
from http.server import BaseHTTPRequestHandler
from pathlib import Path
from threading import Thread
import zipfile

import pytest
from playwright.sync_api import sync_playwright

from chromium_env import ensure_chromium_env, headed_chromium_executable
from tests.support.browser_extension_bundle import build_extension_bundle
from tests.support.loopback import LoopbackThreadingHTTPServer

pytestmark = pytest.mark.visual
ROOT = Path(__file__).resolve().parents[2]


def test_packaged_worker_observes_main_response_of_controlled_local_page(tmp_path):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_GET(self):
            if self.path == '/favicon.ico':
                self.send_response(204)
                self.send_header('Content-Length', '0')
                self.end_headers()
                return
            if self.path == '/redirect':
                self.send_response(302)
                self.send_header('Location', '/status/429')
                self.send_header('Content-Length', '0')
                self.end_headers()
                return
            if self.path == '/resource':
                status, body, mime = 500, b'fixture resource', 'text/plain'
            else:
                status = int(self.path.removeprefix('/status/'))
                body = (b'<html><body>fixture page <img src="/resource">'
                        b'<iframe src="/resource"></iframe></body></html>')
                mime = 'text/html'
            self.send_response(status)
            self.send_header('Content-Type', mime)
            self.send_header('Content-Length', str(len(body)))
            if status == 429:
                self.send_header('Retry-After', '60')
            self.end_headers()
            self.wfile.write(body)

    archive = build_extension_bundle(ROOT, tmp_path / 'checkout', store=False)
    extension = tmp_path / 'extension'
    with zipfile.ZipFile(archive) as bundle:
        bundle.extractall(extension)
    with LoopbackThreadingHTTPServer(('127.0.0.1', 0), Handler) as server:
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            ensure_chromium_env()
            with sync_playwright() as playwright:
                browser = playwright.chromium.launch_persistent_context(
                    str(tmp_path / 'profile'), channel='chromium', headless=False,
                    executable_path=headed_chromium_executable() or None,
                    args=['--headless=new', f'--disable-extensions-except={extension}',
                          f'--load-extension={extension}'])
                try:
                    worker = (browser.service_workers[0] if browser.service_workers
                              else browser.wait_for_event('serviceworker', timeout=15000))
                    base = f'http://127.0.0.1:{server.server_port}'
                    for path, expected in [(f'/status/{code}', code) for code in (200, 403, 429, 404, 500)] + [('/redirect', 429)]:
                        result = worker.evaluate('(url) => cmdFetchUrl({url})', base + path)
                        assert result['mainDocument']['status'] == expected, result
                        if expected == 429:
                            assert result['mainDocument']['retryAfter'] == '60'
                    paired = worker.evaluate(
                        '(urls) => Promise.all(urls.map(url => cmdFetchUrl({url})))',
                        [base + '/status/200', base + '/status/429'])
                    assert [row['mainDocument']['status'] for row in paired] == [200, 429]
                finally:
                    browser.close()
        finally:
            server.shutdown()
            thread.join()
