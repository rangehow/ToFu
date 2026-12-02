"""Browser preparation uses the bounded, progress-reporting child owner."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

import pytest
import serverctl
from serverctl_pkg import native_engine

pytestmark = pytest.mark.unit


def test_browser_preparation_relays_progress_and_owns_descendants(tmp_path, monkeypatch, capsys):
    script = tmp_path / 'chromium_env.py'
    script.write_text('import sys; print("browser download progress", file=sys.stderr)')
    monkeypatch.setattr(serverctl, 'PROJECT', str(tmp_path))
    assert serverctl._ensure_canary_browser({'TOFU_PYTHON': sys.executable}) == ''
    assert 'browser download progress' in capsys.readouterr().err


@pytest.mark.parametrize('failure', [RuntimeError('browser download failed'), OSError('cannot launch browser checker')])
def test_browser_preparation_failure_is_actionable(tmp_path, monkeypatch, failure):
    monkeypatch.setattr(serverctl, 'PROJECT', str(tmp_path))
    calls = []
    def run(command, **kwargs):
        calls.append((command, kwargs))
        raise failure
    monkeypatch.setattr(native_engine, '_run', run)
    error = serverctl._ensure_canary_browser({'TOFU_PYTHON': sys.executable})
    assert str(failure) in error
    assert 'headless Chromium' in error
    assert calls[0][1]['progress']
    assert calls[0][1]['timeout'] == serverctl._FRONTEND_REPAIR_TIMEOUT_SECONDS


def test_status_retains_preparation_failure_beside_foreign_lock_problem(tmp_path):
    """Rust `tofu ctl status` surfaces both lastError and planned lastFailureReason."""
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
    import threading

    repo = Path(__file__).resolve().parents[2]
    configured = os.environ.get('TOFU_MANAGER_BINARY')
    binary = None
    if configured and configured != 'python':
        cand = Path(configured).with_name('tofu')
        if cand.is_file() and os.access(cand, os.X_OK):
            binary = cand
    if binary is None:
        for cand in (repo / 'target/release/tofu', repo / 'target/debug/tofu'):
            if cand.is_file() and os.access(cand, os.X_OK):
                binary = cand
    if binary is None:
        found = shutil.which('tofu')
        if found:
            binary = Path(found)
    if binary is None:
        pytest.skip('`tofu` binary not available')

    payload = {
        'ok': True, 'running': False, 'observed': 'conflict', 'ready': False,
        'lastError': 'instance lock names previous host',
        'lastWorkerExitKind': 'planned', 'lastWorkerExitReason': 'manual',
        'lastFailureReason': 'resident service preparation failed: cannot read source',
    }

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            body = json.dumps(payload).encode('utf-8')
            self.send_response(200)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    srv = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    try:
        result = subprocess.run(
            [str(binary), 'ctl', 'status', '--project', str(tmp_path),
             '--supervisor-port', str(srv.server_address[1])],
            capture_output=True, text=True, timeout=15,
        )
    finally:
        srv.shutdown()
    assert 'instance lock names previous host' in result.stdout
    assert 'resident service preparation failed: cannot read source' in result.stdout
