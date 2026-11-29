"""Preserved real-Chromium spec, disabled without verified OS isolation."""
from http.server import BaseHTTPRequestHandler
import json
from pathlib import Path
from queue import Queue
from threading import Thread
import zipfile

import pytest
from playwright.sync_api import sync_playwright

import lib
from lib.browser.queue import _dispatch, _operator_ban
from chromium_env import ensure_chromium_env, headed_chromium_executable
from tests.support.browser_extension_bundle import build_extension_bundle
from tests.support.loopback import LoopbackThreadingHTTPServer

pytestmark = pytest.mark.visual
ROOT = Path(__file__).resolve().parents[2]


def _require_isolated_chromium():
    pytest.skip(
        'Chromium disabled: verified external network and IPC isolation for '
        'destination IPs, AF_UNIX peers, and inherited/passed descriptors is unavailable'
    )


def test_blocked_policy_never_dispatches_chromium_and_empty_policy_recovers(tmp_path, monkeypatch):
    _require_isolated_chromium()
    requests = []

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_GET(self):
            requests.append((self.headers['Host'], self.path, self.headers.get('Sec-Fetch-Dest')))
            if self.path == '/start':
                self.send_response(302)
                self.send_header('Location', f'http://localhost:{self.server.server_port}/blocked')
                self.send_header('Content-Length', '0')
                self.end_headers()
                return
            body = b'<html><body>synthetic controlled page</body></html>'
            self.send_response(200)
            self.send_header('Content-Type', 'text/html')
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    settings = tmp_path / 'server_config.json'
    def set_policy(entries):
        settings.write_text(json.dumps({'search': {'skip_domains_schema': 2,
                                                   'skip_domains': entries}}))
    set_policy(['localhost'])
    monkeypatch.setattr(_operator_ban, 'config_path', lambda _name: str(settings))
    monkeypatch.setattr(lib, '_SAVED_CONFIG', {})
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', set())
    monkeypatch.setattr(_dispatch, '_commands', {})
    monkeypatch.setattr(_dispatch, 'is_extension_connected', lambda *a, **k: True)
    monkeypatch.setattr(_dispatch, '_cleanup_stale', lambda: None)
    events = Queue()
    monkeypatch.setattr(_dispatch, '_wake_async_waiters', lambda *_: events.put('queued'))

    archive = build_extension_bundle(ROOT, tmp_path / 'checkout', store=False)
    extension = tmp_path / 'extension'
    with zipfile.ZipFile(archive) as bundle:
        bundle.extractall(extension)
    with LoopbackThreadingHTTPServer(('127.0.0.1', 0), Handler) as server:
        server_thread = Thread(target=server.serve_forever, daemon=True)
        server_thread.start()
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
                    url = f'http://127.0.0.1:{server.server_port}/start'
                    def dispatch():
                        result = []
                        def run():
                            result.append(_dispatch.send_browser_command(
                                'fetch_url', {'url': url, 'skipDomains': []}, timeout=30,
                                client_id='device-a', owner_user_id='41'))
                            events.put('settled')
                        thread = Thread(target=run)
                        thread.start()
                        first = events.get(timeout=30)
                        if first == 'queued':
                            commands = _dispatch.get_pending_commands(
                                client_id='device-a', owner_user_id='41')
                            assert len(commands) == 1
                            command = commands[0]
                            response = worker.evaluate('params => cmdFetchUrl(params)', command['params'])
                            assert _dispatch.resolve_command(
                                command['id'], client_id='device-a', owner_user_id='41',
                                result=response)
                            assert events.get(timeout=30) == 'settled'
                        thread.join(30)
                        assert not thread.is_alive()
                        return result[0]

                    blocked_result, blocked_error = dispatch()
                    assert blocked_result is None
                    assert 'browser_policy_unenforceable' in blocked_error
                    assert requests == []  # neither probe, document, nor subresource starts

                    # A removed operator ban restores the same legacy extension;
                    # the browser is not permanently disabled.
                    set_policy([])
                    result, error = dispatch()
                    assert error is None
                    assert result['mainDocument']['status'] == 200
                    destination = [r for r in requests if r[0].startswith('localhost:')]
                    assert {r[2] for r in destination} >= {'empty', 'document'}
                    print('blocked-policy target requests=0; no-policy destination trace=', destination)
                finally:
                    browser.close()
        finally:
            server.shutdown()
            server_thread.join()
