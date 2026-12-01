"""tests/agent_core/test_agent_reachability_probe.py — the proxy-URL root fixes
(owner incident 2026-08-03).

A connect line minted while browsing through an SSO-fronted gateway
carries an address a node cannot use directly: the edge 401s every request
before Tofu sees it. Pins:

  1. ``_host_reachability`` classifies the mint-context host so the
     panel can warn at mint time;
  2. Rust ``tofu-node`` classifies Tofu's 401 (``Auth``) vs a gateway's 401
     (``Proxy``) vs 200 (``Ok``) vs 503 (``Http(503)``) on its real poll loop.
"""
from __future__ import annotations

import http.server
import json
import os
import subprocess
import threading
import time

import pytest

from tests.support.tofu_node import node_command

pytestmark = pytest.mark.unit


# ── 1. mint-context host classification ─────────────────────────────

def test_host_reachability_loopback_shapes():
    from routes.api_v1.desktop import _host_reachability
    assert _host_reachability('127.0.0.1:15000') == 'loopback'
    assert _host_reachability('localhost:15000') == 'loopback'
    assert _host_reachability('localhost') == 'loopback'
    assert _host_reachability('[::1]:15000') == 'loopback'
    assert _host_reachability('') == 'loopback'


def test_host_reachability_private_lan():
    from routes.api_v1.desktop import _host_reachability
    assert _host_reachability('10.128.175.30:15000') == 'private'
    assert _host_reachability('192.168.1.10:15000') == 'private'
    assert _host_reachability('172.16.0.5') == 'private'


def test_host_reachability_public_hostname_is_the_proxy_case():
    from routes.api_v1.desktop import _host_reachability
    # The exact incident host: a cloud-IDE preview proxy behind SSO.
    assert _host_reachability(
        '5665bc99-279b-vscode-zw05.mlp.internal.example.com') == 'public'
    assert _host_reachability('tofu.example.com') == 'public'
    assert _host_reachability('8.8.8.8:15000') == 'public'


# ── 2. Rust tofu-node status classification over loopback HTTP ──────

def _observe_rust_status(tmp_path, status_code: int, payload: dict) -> str:
    """Start Rust ``tofu-node`` against one scripted poll answer; return its logged status line."""
    polled = threading.Event()
    body = json.dumps(payload).encode('utf-8')

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_POST(self):  # noqa: N802
            size = int(self.headers.get('Content-Length') or 0)
            if size:
                self.rfile.read(size)
            self.send_response(status_code)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            polled.set()

    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    url = f'http://127.0.0.1:{server.server_address[1]}'
    cfg = tmp_path / f'cfg-{status_code}-{time.monotonic_ns()}.json'
    log_path = tmp_path / f'node-{status_code}-{time.monotonic_ns()}.log'
    env = dict(os.environ, TOFU_DESKTOP_CONFIG=str(cfg), NO_PROXY='*', no_proxy='*')
    with log_path.open('ab') as fh:
        proc = subprocess.Popen(
            node_command('--server', url, '--bridge-token', 'secret', '--poll-interval', '0.02'),
            env=env, stdin=subprocess.DEVNULL, stdout=fh, stderr=subprocess.STDOUT,
        )
    try:
        assert polled.wait(10), 'tofu-node never polled'
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline:
            text = log_path.read_text(encoding='utf-8', errors='replace')
            for line in text.splitlines():
                if 'Link status:' in line:
                    return line
            time.sleep(0.02)
        raise AssertionError('no Link status logged:\n' + log_path.read_text(errors='replace'))
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


def test_rust_node_proxy_401_is_named_proxy_not_auth(tmp_path):
    line = _observe_rust_status(tmp_path, 401, {'error': 'Unauthorized'})
    assert 'Link status: Proxy' in line, line


def test_rust_node_tofu_401_is_auth(tmp_path):
    line = _observe_rust_status(tmp_path, 401, {'ok': False, 'error': {'code': 'unauthorized'}})
    assert 'Link status: Auth' in line, line


def test_rust_node_200_is_ok_and_503_is_http(tmp_path):
    ok_line = _observe_rust_status(tmp_path, 200, {'commands': []})
    assert 'Link status: Ok' in ok_line, ok_line
    http_line = _observe_rust_status(tmp_path, 503, {})
    assert 'Link status: Http(503)' in http_line, http_line
