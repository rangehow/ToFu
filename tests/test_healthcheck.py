"""Tests for Rust ``tofu healthcheck`` / ``tofu doctor`` and the ``healthcheck.py`` shim.

Verifies:
  - ``healthcheck.py`` no longer imports ``lib.storage_authority_sql`` and delegates
    cleanly to the compiled Rust ``tofu`` binary (failing closed when absent).
  - ``tofu healthcheck --runtime`` probes ``/api/health``, enforces nested
    ``storage.ready == true``, verifies ``/`` serves HTML, respects ``--wait``,
    supports ``--json``, and validates arguments with exit code 2.
  - ``tofu healthcheck`` (default mode) runs native Rust storage-authority,
    binary-inventory, HTML-asset, and CDN-leak diagnostics cleanly.
"""
from __future__ import annotations

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import threading
import time

import pytest

from tofu_db._loopback import bind_ephemeral_loopback

pytestmark = pytest.mark.unit

REPO = Path(__file__).resolve().parents[1]
HC = REPO / 'healthcheck.py'


def _free_port() -> int:
    with socket.socket() as sock:
        bind_ephemeral_loopback(sock)
        return int(sock.getsockname()[1])


def _is_executable(path: Path) -> bool:
    return path.is_file() and os.access(path, os.X_OK)


def _discover_cargo() -> str | None:
    found = shutil.which('cargo')
    if found:
        return found
    for home in (os.environ.get('CARGO_HOME'), str(Path.home() / '.cargo')):
        if home and (Path(home) / 'bin' / 'cargo').is_file():
            return str(Path(home) / 'bin' / 'cargo')
    return None


@pytest.fixture(scope='module')
def tofu_binary(tmp_path_factory) -> Path:
    configured = os.environ.get('TOFU_MANAGER_BINARY')
    if configured and configured != 'python':
        sibling = Path(configured).with_name('tofu')
        if _is_executable(sibling):
            return sibling
    for candidate in (
        REPO / 'target' / 'release' / 'tofu',
        REPO / 'target' / 'debug' / 'tofu',
    ):
        if _is_executable(candidate):
            return candidate
    cargo = _discover_cargo()
    if cargo is None:
        pytest.skip('`tofu` binary not found and cargo unavailable')
    target = tmp_path_factory.getbasetemp().parent / 'tofu-cli-hc-target'
    subprocess.run(
        [cargo, 'build', '--locked', '--offline', '-p', 'tofu-cli', '--bin', 'tofu'],
        cwd=REPO,
        check=True,
        env={**os.environ, 'CARGO_TARGET_DIR': str(target)},
    )
    built = target / 'debug' / 'tofu'
    assert _is_executable(built)
    return built


def _serve_fake_app(health_payload: dict, *, start_delay: float = 0.0, html: bytes = b'<html><body>ok</body></html>'):
    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path == '/api/health':
                body = json.dumps(health_payload).encode('utf-8')
                self.send_response(200)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            elif self.path == '/':
                self.send_response(200)
                self.send_header('Content-Type', 'text/html')
                self.send_header('Content-Length', str(len(html)))
                self.end_headers()
                self.wfile.write(html)
            else:
                self.send_response(404)
                self.end_headers()

        def log_message(self, *args):
            pass

    srv = ThreadingHTTPServer(('127.0.0.1', 0), Handler)

    def _run():
        if start_delay:
            time.sleep(start_delay)
        srv.serve_forever()

    threading.Thread(target=_run, daemon=True).start()
    return srv, srv.server_address[1]


def test_healthcheck_py_has_no_storage_authority_sql_import():
    source = HC.read_text(encoding='utf-8')
    assert 'storage_authority_sql' not in source
    assert len(source.splitlines()) < 120


def test_healthcheck_shim_fails_closed_when_tofu_absent(tmp_path):
    shim = tmp_path / 'healthcheck.py'
    shutil.copy(HC, shim)
    res = subprocess.run(
        [sys.executable, str(shim), '--runtime'],
        cwd=tmp_path,
        env={'PATH': '', 'PYTHONPATH': str(REPO), 'HOME': str(tmp_path)},
        capture_output=True, text=True, timeout=15,
    )
    assert res.returncode == 1
    assert 'cargo build --release -p tofu-cli --bin tofu' in res.stderr


def test_healthcheck_shim_delegates_runtime_and_arg_validation(tofu_binary: Path):
    env = {
        **os.environ,
        'TOFU_MANAGER_BINARY': str(tofu_binary.with_name('tofu-manager')),
    }

    # --help returns 0 quickly
    help_res = subprocess.run(
        [sys.executable, str(HC), '--help'],
        cwd=REPO, env=env, capture_output=True, text=True, timeout=10,
    )
    assert help_res.returncode == 0
    assert 'audit a source checkout' in help_res.stdout

    # Strict runtime flags rejected with exit 2
    bad_combo = subprocess.run(
        [sys.executable, str(HC), '--require-browser'],
        cwd=REPO, env=env, capture_output=True, text=True, timeout=10,
    )
    assert bad_combo.returncode == 2
    assert 'require --runtime' in bad_combo.stderr

    bad_port = subprocess.run(
        [sys.executable, str(HC), '--runtime', '--port', 'not-a-port'],
        cwd=REPO, env=env, capture_output=True, text=True, timeout=10,
    )
    assert bad_port.returncode == 2
    assert '1 to 65535' in bad_port.stderr

    # Healthy runtime probe passes
    healthy_payload = {
        'ok': True, 'version': '0.19.4', 'bootId': 'abc123def456',
        'storage': {'ready': True, 'backend': 'tofudb', 'state': 'ready', 'pid': 42},
    }
    srv, port = _serve_fake_app(healthy_payload, start_delay=0.3)
    try:
        ok_res = subprocess.run(
            [sys.executable, str(HC), '--runtime', '--port', str(port), '--wait', '10', '--json'],
            cwd=REPO, env=env, capture_output=True, text=True, timeout=20,
        )
    finally:
        srv.shutdown()
    assert ok_res.returncode == 0, ok_res.stdout + ok_res.stderr
    report = json.loads(ok_res.stdout)
    assert report['healthy'] is True
    assert report['storageReady'] is True
    assert report['indexHtmlOk'] is True


def test_healthcheck_runtime_fails_closed_on_missing_or_unready_storage(tofu_binary: Path):
    env = {
        **os.environ,
        'TOFU_MANAGER_BINARY': str(tofu_binary.with_name('tofu-manager')),
    }
    srv, port = _serve_fake_app({'ok': True, 'version': '0.19.4'})
    try:
        missing = subprocess.run(
            [sys.executable, str(HC), '--runtime', '--port', str(port)],
            cwd=REPO, env=env, capture_output=True, text=True, timeout=15,
        )
    finally:
        srv.shutdown()
    assert missing.returncode == 1
    assert 'storage sidecar NOT ready' in missing.stdout

    dead = subprocess.run(
        [sys.executable, str(HC), '--runtime', '--port', str(_free_port()), '--wait', '0'],
        cwd=REPO, env=env, capture_output=True, text=True, timeout=15,
    )
    assert dead.returncode == 1
    assert 'not answering' in dead.stdout
    assert '\x1b[' not in dead.stdout


def test_healthcheck_checkout_mode_passes_on_repo(tofu_binary: Path):
    closed = _free_port()
    res = subprocess.run(
        [
            str(tofu_binary), 'healthcheck',
            '--project', str(REPO),
            '--supervisor-port', str(closed),
            '--port', str(closed),
            '--front-port', str(closed),
            '--json',
        ],
        cwd=REPO,
        env={**os.environ, 'TOFU_DATA_LAYOUT': 'intree'},
        capture_output=True, text=True, timeout=30,
    )
    assert res.returncode == 0, res.stdout + res.stderr
    report = json.loads(res.stdout)
    assert report['healthy'] is True
    assert report['htmlAssets']['ok'] is True
    assert report['cdnLeaks']['ok'] is True
    assert report['frontendEsmGuards']['ok'] is True
    assert report['binariesFound'] >= 1
