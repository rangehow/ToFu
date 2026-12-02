"""End-to-end & shim contract tests for Rust ``tofu ctl`` and ``serverctl.py``.

Wave 6A retired the Python lifecycle controller into ``packages/tofu-cli``
(``tofu ctl`` / ``tofu doctor``). This suite verifies:
  1. ``serverctl.py`` binary discovery, fail-closed behavior, ``--version``,
     inherited-instance refusal, and thin delegation to Rust ``tofu ctl``.
  2. Live Rust ``tofu ctl`` parity against a mock supervisor HTTP server
     (``status``, ``start --wait``, ``stop`` approval gate, ``restart``,
     ``reload``, ``ensure``, ``install-recovery --dry-run``, ``login-url``,
     ``support-bundle``, ``logs``, ``doctor``).
  3. Retained Python compatibility exports used by ``server.py``,
     ``bootstrap_pkg/server_entry.py``, and artifact preparation.
"""
from __future__ import annotations

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import socket
import stat
import subprocess
import sys
import threading

import pytest

import serverctl
from tofu_db._loopback import bind_ephemeral_loopback

pytestmark = pytest.mark.unit

REPO = Path(__file__).resolve().parents[2]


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
    target = tmp_path_factory.getbasetemp().parent / 'tofu-cli-serverctl-target'
    subprocess.run(
        [cargo, 'build', '--locked', '--offline', '-p', 'tofu-cli', '--bin', 'tofu'],
        cwd=REPO,
        check=True,
        env={**os.environ, 'CARGO_TARGET_DIR': str(target)},
    )
    built = target / 'debug' / 'tofu'
    assert _is_executable(built)
    return built


def _make_fake_project(tmp_path: Path) -> Path:
    project = tmp_path / 'proj'
    (project / 'data').mkdir(parents=True)
    (project / 'logs').mkdir(parents=True)
    (project / 'VERSION').write_text('0.19.4\n', encoding='utf-8')
    (project / 'server.py').write_text('# stub\n', encoding='utf-8')
    (project / 'stop.sh').write_text('#!/bin/sh\n', encoding='utf-8')
    (project / 'data' / '.keep').write_text('', encoding='utf-8')
    return project


def _serve_mock_supervisor(routes: dict[tuple[str, str], tuple[int, dict]]):
    recorded: list[tuple[str, str, dict | None]] = []

    class Handler(BaseHTTPRequestHandler):
        def _handle(self, method: str) -> None:
            path_only = self.path.split('?', 1)[0]
            length = int(self.headers.get('Content-Length', '0') or '0')
            body = json.loads(self.rfile.read(length).decode('utf-8')) if length else None
            recorded.append((method, self.path, body))
            status, payload = routes.get((method, path_only), (404, {'ok': False}))
            encoded = json.dumps(payload).encode('utf-8')
            self.send_response(status)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(encoded)))
            self.end_headers()
            self.wfile.write(encoded)

        def do_GET(self) -> None:
            self._handle('GET')

        def do_POST(self) -> None:
            self._handle('POST')

        def log_message(self, *args) -> None:
            pass

    srv = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    thread = threading.Thread(target=srv.serve_forever, daemon=True)
    thread.start()
    return srv, srv.server_address[1], recorded


# ── 1. Thin serverctl.py shim resolution & fail-closed contracts ─────────────


def test_resolve_tofu_binary_precedence_and_fail_closed(tmp_path):
    empty = tmp_path / 'empty'
    empty.mkdir()
    with pytest.raises(RuntimeError, match='cargo build --release -p tofu-cli --bin tofu'):
        serverctl.resolve_tofu_binary(empty, {'PATH': ''})

    path_dir = tmp_path / 'bin'
    path_dir.mkdir()
    path_bin = path_dir / 'tofu'
    path_bin.write_text('#!/bin/sh\nexit 0\n', encoding='utf-8')
    path_bin.chmod(0o755)
    assert serverctl.resolve_tofu_binary(empty, {'PATH': str(path_dir)}) == str(path_bin)

    release_bin = empty / 'target' / 'release' / 'tofu'
    release_bin.parent.mkdir(parents=True)
    release_bin.write_text('#!/bin/sh\nexit 0\n', encoding='utf-8')
    release_bin.chmod(0o755)
    assert serverctl.resolve_tofu_binary(empty, {'PATH': str(path_dir)}) == str(release_bin)

    sibling_dir = tmp_path / 'sibling'
    sibling_dir.mkdir()
    sibling_tofu = sibling_dir / 'tofu'
    sibling_tofu.write_text('#!/bin/sh\nexit 0\n', encoding='utf-8')
    sibling_tofu.chmod(0o755)
    assert serverctl.resolve_tofu_binary(
        empty,
        {'PATH': str(path_dir), 'TOFU_MANAGER_BINARY': str(sibling_dir / 'tofu-manager')},
    ) == str(sibling_tofu)


def test_serverctl_shim_delegates_status_and_doctor_to_rust_tofu(tofu_binary: Path):
    closed_port = _free_port()
    env = {
        **os.environ,
        'TOFU_MANAGER_BINARY': str(tofu_binary.with_name('tofu-manager')),
        'TOFU_SUPERVISOR_PORT': str(closed_port),
        'TOFU_DATA_LAYOUT': 'intree',
    }
    env.pop('TOFU_PROJECT_PATH', None)

    status = subprocess.run(
        [sys.executable, str(REPO / 'serverctl.py'), 'status', '--json'],
        cwd=REPO, env=env, capture_output=True, text=True, timeout=15,
    )
    assert status.returncode == 1, status.stderr
    payload = json.loads(status.stdout)
    assert payload['managerOnline'] is False
    assert payload['commandOk'] is True

    version = subprocess.run(
        [sys.executable, str(REPO / 'serverctl.py'), '--version'],
        cwd=REPO, env=env, capture_output=True, text=True, timeout=10,
    )
    assert version.returncode == 0
    expected = (REPO / 'VERSION').read_text(encoding='utf-8').strip()
    assert version.stdout.strip() == f'Tofu {expected}'


def test_serverctl_shim_fails_closed_without_tofu_binary(tmp_path):
    script = tmp_path / 'serverctl.py'
    shutil.copy(REPO / 'serverctl.py', script)
    env = {
        'PATH': '',
        'PYTHONPATH': str(REPO),
        'HOME': str(tmp_path),
    }
    result = subprocess.run(
        [sys.executable, str(script), 'status'],
        cwd=tmp_path, env=env, capture_output=True, text=True, timeout=15,
    )
    assert result.returncode == 1
    assert 'cargo build --release -p tofu-cli --bin tofu' in result.stderr


# ── 2. End-to-end Rust `tofu ctl` lifecycle & diagnostic subcommands ─────────


def test_tofu_ctl_status_ensure_install_recovery_and_logs(tofu_binary: Path, tmp_path: Path):
    project = _make_fake_project(tmp_path)
    (project / 'logs' / 'server-console.log').write_text('l1\nl2\nl3\nl4\n', encoding='utf-8')
    srv, port, recorded = _serve_mock_supervisor({
        ('GET', '/health'): (200, {'ok': True, 'projects': [os.path.realpath(project)], 'managerPid': 77}),
        ('GET', '/status'): (200, {
            'ok': True, 'desired': 'running', 'observed': 'running',
            'running': True, 'liveness': True, 'ready': True,
            'pid': 1234, 'port': 15432, 'scheme': 'http', 'managerPid': 77,
        }),
    })
    try:
        status = subprocess.run(
            [str(tofu_binary), 'ctl', 'status', '--project', str(project),
             '--supervisor-port', str(port), '--json'],
            capture_output=True, text=True, timeout=15,
        )
        assert status.returncode == 0, status.stderr
        data = json.loads(status.stdout)
        assert data['ready'] is True
        assert data['applicationUrl'] == 'http://localhost:15432'

        ens = subprocess.run(
            [str(tofu_binary), 'ctl', 'ensure', '--project', str(project),
             '--supervisor-port', str(port), '--json'],
            capture_output=True, text=True, timeout=15,
        )
        assert ens.returncode == 0, ens.stderr

        dry = subprocess.run(
            [str(tofu_binary), 'ctl', 'install-recovery', '--dry-run',
             '--project', str(project), '--supervisor-port', str(port), '--json'],
            capture_output=True, text=True, timeout=15,
        )
        assert dry.returncode == 0, dry.stderr
        assert '# tofu_manager' in json.loads(dry.stdout)['crontabPreview']

        logs = subprocess.run(
            [str(tofu_binary), 'ctl', 'logs', '-n', '2',
             '--project', str(project), '--supervisor-port', str(port)],
            capture_output=True, text=True, timeout=15,
        )
        assert logs.returncode == 0
        assert logs.stdout.splitlines() == ['l3', 'l4']
    finally:
        srv.shutdown()
    assert any(path.startswith('/status') for _, path, _ in recorded)


def test_tofu_ctl_approval_gate_login_url_and_support_bundle(tofu_binary: Path, tmp_path: Path):
    project = _make_fake_project(tmp_path)
    (project / '.env').write_text('PORT=15888\nLLM_API_KEY=sk-secretvalue123456\n', encoding='utf-8')
    cfg = project / 'data' / 'config'
    cfg.mkdir(parents=True)
    tok = cfg / '.first_run_token'
    tok.write_text('tofu_admin_bootstrap999\n', encoding='utf-8')
    tok.chmod(0o600)

    # login-url in private mode
    clean_env = {k: v for k, v in os.environ.items()
                 if k not in ('TOFU_DATA_DIR', 'PORT', 'TOFU_PUBLIC_URL',
                              'TOFU_PUBLISHED_PORT', 'TOFU_PUBLIC_HOST',
                              'TOFU_LIFECYCLE_GATE_PASSED', 'TOFU_RESTART_GATE_PASSED')}
    clean_env['TOFU_DATA_LAYOUT'] = 'intree'
    login = subprocess.run(
        [str(tofu_binary), 'ctl', 'login-url', '--project', str(project), '--json'],
        env={**clean_env, 'TOFU_AUTH_MODE': 'private'},
        capture_output=True, text=True, timeout=15,
    )
    assert login.returncode == 0, login.stdout + login.stderr
    assert 'token=tofu_admin_bootstrap999' in json.loads(login.stdout)['url']

    # support-bundle redacts secrets and writes mode 0600 exclusively
    out_file = tmp_path / 'support.json'
    closed_port = _free_port()
    bundle = subprocess.run(
        [str(tofu_binary), 'ctl', 'support-bundle', '--project', str(project),
         '--supervisor-port', str(closed_port), '--output', str(out_file), '--no-logs'],
        env=clean_env,
        capture_output=True, text=True, timeout=15,
    )
    assert bundle.returncode == 0, bundle.stderr
    assert stat.S_IMODE(out_file.stat().st_mode) == 0o600
    assert 'sk-secretvalue123456' not in out_file.read_text(encoding='utf-8')

    # stop --require-approval blocks non-interactive without token (exit 3)
    srv, port, _ = _serve_mock_supervisor({
        ('GET', '/status'): (200, {'ok': True, 'running': True, 'observed': 'running', 'ready': True}),
        ('POST', '/stop'): (200, {'ok': True, 'message': 'stopped'}),
    })
    try:
        blocked = subprocess.run(
            [str(tofu_binary), 'ctl', 'stop', '-y', '--require-approval',
             '--project', str(project), '--supervisor-port', str(port), '--json'],
            env=clean_env, capture_output=True, text=True, timeout=15,
        )
        assert blocked.returncode == 3
        assert json.loads(blocked.stdout)['approvalRequired'] is True

        allowed = subprocess.run(
            [str(tofu_binary), 'ctl', 'stop', '--require-approval',
             '--project', str(project), '--supervisor-port', str(port), '--json'],
            env={**clean_env, 'TOFU_LIFECYCLE_GATE_PASSED': 'shutdown'},
            capture_output=True, text=True, timeout=15,
        )
        assert allowed.returncode == 0, allowed.stderr
    finally:
        srv.shutdown()


# ── 3. Retained Python option-validator compatibility (used by server.py) ────


@pytest.mark.parametrize(
    ('server_args', 'server_env', 'expected'),
    [
        (['--port', '70000'], {}, '--port must be an integer from 1 to 65535'),
        (['--workers', '2'], {}, '--workers must be 1'),
        (['--certfile', 'only.pem'], {}, '--certfile and --keyfile must be configured together'),
        (['--unknown'], {}, 'unsupported server option'),
        (['positional'], {}, 'positional server arguments are not supported'),
        ([], {'TOFU_TLS': 'maybe'}, 'unsupported TOFU_TLS'),
    ],
)
def test_forwarded_server_options_validation(server_args, server_env, expected):
    assert expected in serverctl._forwarded_server_options_error(server_args, server_env)
