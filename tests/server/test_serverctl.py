"""Exec-shim and Rust ``tofu ctl`` contracts for the retired ``serverctl.py``.

``serverctl.py`` is a pure ``execve`` shim: it contains no manager client,
approval gate, frontend builder or engine preparation. These tests pin the
historical CLI spelling, fail-closed binary discovery, absence of an
application import, and the native ``tofu ctl prepare-frontend`` surface that
replaced its last Python command.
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
import time

import pytest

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


def _shim_environment(tofu: Path, **extra: str) -> dict[str, str]:
    """Point the shim's manager-override path at a sibling ``tofu`` binary."""
    bindir = tofu.parent
    manager = bindir / 'tofu-manager'
    if not manager.is_file():
        manager.write_text('#!/bin/sh\nexit 0\n', encoding='utf-8')
        manager.chmod(0o755)
    environment = {
        **os.environ,
        'TOFU_MANAGER_BINARY': str(manager),
        'TOFU_DATA_LAYOUT': 'intree',
        **extra,
    }
    environment.pop('TOFU_PROJECT_PATH', None)
    return environment


def _make_fake_project(tmp_path: Path) -> Path:
    project = tmp_path / 'proj'
    (project / 'data').mkdir(parents=True)
    (project / 'logs').mkdir(parents=True)
    (project / 'VERSION').write_text('0.19.4\n', encoding='utf-8')
    (project / 'server.py').write_text('# stub\n', encoding='utf-8')
    (project / 'stop.sh').write_text('#!/bin/sh\n', encoding='utf-8')
    return project


def _serve_mock_supervisor(routes: dict[tuple[str, str], tuple[int, dict]], *, delay: float = 0.0):
    recorded: list[tuple[str, str, dict | None]] = []

    class Handler(BaseHTTPRequestHandler):
        def _handle(self, method: str) -> None:
            if delay:
                time.sleep(delay)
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


# ── shim resolution, diagnostics and no application import ──────────────────


def test_resolve_tofu_binary_precedence_and_fail_closed(tmp_path):
    import serverctl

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


@pytest.mark.parametrize('args,output', [
    (['--help'], 'Manage Tofu through the Rust `tofu ctl`'),
    (['--version'], 'Tofu '),
    (['--bad-option'], 'error:'),
])
def test_shim_diagnostics_never_import_the_application(tmp_path, args, output):
    (tmp_path / 'sitecustomize.py').write_text(
        "import sys\n"
        "class RejectApplication:\n"
        " def find_spec(self, fullname, *args):\n"
        "  if fullname == 'lib' or fullname.startswith('lib.'):\n"
        "   raise RuntimeError('application imported before shim exit')\n"
        "sys.meta_path.insert(0, RejectApplication())\n")
    result = subprocess.run(
        [sys.executable, str(REPO / 'serverctl.py'), *args],
        cwd=tmp_path,
        env={**os.environ, 'PYTHONPATH': str(tmp_path)},
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert output.lower() in (result.stdout + result.stderr).lower()
    assert 'application imported' not in result.stderr


def test_shim_status_fails_closed_without_a_manager(tofu_binary: Path):
    closed_port = _free_port()
    result = subprocess.run(
        [sys.executable, str(REPO / 'serverctl.py'), 'status', '--json'],
        cwd=REPO,
        env=_shim_environment(tofu_binary, TOFU_SUPERVISOR_PORT=str(closed_port)),
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert result.returncode == 1, result.stderr
    payload = json.loads(result.stdout)
    assert payload['managerOnline'] is False
    assert payload['commandOk'] is True


def test_shim_status_execs_tofu_without_a_python_child(tofu_binary: Path):
    srv, port, _ = _serve_mock_supervisor({
        ('GET', '/status'): (200, {
            'ok': True, 'desired': 'running', 'observed': 'running',
            'running': True, 'liveness': True, 'ready': True,
            'pid': 1234, 'port': 15432, 'scheme': 'http',
        }),
    }, delay=1.0)
    try:
        process = subprocess.Popen(
            [sys.executable, str(REPO / 'serverctl.py'), 'status', '--json'],
            cwd=REPO,
            env=_shim_environment(tofu_binary, TOFU_SUPERVISOR_PORT=str(port)),
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        try:
            deadline = time.monotonic() + 5
            cmdline = ''
            while time.monotonic() < deadline and process.poll() is None:
                try:
                    cmdline = Path(f'/proc/{process.pid}/cmdline').read_bytes().decode('utf-8', 'replace')
                except OSError:
                    cmdline = ''
                if 'tofu' in cmdline and 'python' not in cmdline:
                    break
                time.sleep(0.02)
        finally:
            stdout, stderr = process.communicate(timeout=10)
        assert process.returncode == 0, stderr
        argv0 = cmdline.split('\0', 1)[0]
        assert argv0.rsplit('/', 1)[-1] == 'tofu', cmdline
        assert json.loads(stdout)['ready'] is True
    finally:
        srv.shutdown()


def test_shim_fails_closed_without_tofu_binary(tmp_path):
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


def test_shim_refuses_an_inherited_instance_environment(tmp_path):
    result = subprocess.run(
        [sys.executable, str(REPO / 'serverctl.py'), 'start'],
        cwd=REPO,
        env={**os.environ, 'TOFU_PROJECT_PATH': str(tmp_path / 'live-checkout')},
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert result.returncode == 2
    assert 'Refused' in result.stderr
    assert str(tmp_path / 'live-checkout') in result.stderr
    assert 'Nothing was changed' in result.stderr


# ── native `tofu ctl prepare-frontend` coverage ────────────────────────────


def _write_fake_frontend(project: Path) -> None:
    scripts = project / 'scripts'
    scripts.mkdir(parents=True)
    (scripts / 'build_frontend.mjs').write_text('// fixture\n', encoding='utf-8')
    (project / 'node_modules' / 'vite').mkdir(parents=True)
    (project / 'node_modules' / 'vite' / 'package.json').write_text('{}\n', encoding='utf-8')
    (scripts / 'verify_frontend_dist.py').write_text(
        'from pathlib import Path\n'
        'import sys\n'
        'root = Path(__file__).resolve().parents[1]\n'
        'if "--source-fingerprint" in sys.argv:\n'
        '    print("v1")\n'
        '    raise SystemExit(0)\n'
        'if (root / "built").read_text() != "v1":\n'
        '    print("frontend artifact validation failed: stale", file=sys.stderr)\n'
        '    raise SystemExit(1)\n'
        'print("validated")\n',
        encoding='utf-8',
    )
    node = project / 'fake-node'
    node.write_text(
        '#!/bin/sh\n'
        'if [ "$1" = "--version" ]; then echo v20.0.0; exit 0; fi\n'
        'printf v1 > built\n',
        encoding='utf-8',
    )
    node.chmod(0o755)
    (project / 'chromium_env.py').write_text(
        'from pathlib import Path\n'
        'Path(__file__).with_name("browser-ok").write_text("yes")\n',
        encoding='utf-8',
    )


def test_tofu_ctl_prepare_frontend_builds_with_canary_and_lock(tofu_binary: Path, tmp_path: Path):
    project = _make_fake_project(tmp_path)
    _write_fake_frontend(project)
    result = subprocess.run(
        [str(tofu_binary), 'ctl', '--project', str(project), 'prepare-frontend',
         '--parts', 'frontend', '--operation', 'unit'],
        env={**os.environ, 'TOFU_NODE': str(project / 'fake-node'), 'TOFU_DATA_LAYOUT': 'intree'},
        capture_output=True, text=True, timeout=30,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert 'Frontend artifact is ready.' in result.stdout
    assert (project / 'built').read_text() == 'v1'
    assert (project / 'browser-ok').is_file()
    assert (project / 'data' / '.frontend-build.lock').is_file()


def test_tofu_ctl_prepare_frontend_reports_a_failed_build(tofu_binary: Path, tmp_path: Path):
    project = _make_fake_project(tmp_path)
    _write_fake_frontend(project)
    (project / 'scripts' / 'build_frontend.mjs').write_text('// fixture\n', encoding='utf-8')
    (project / 'fake-node').write_text(
        '#!/bin/sh\n'
        'if [ "$1" = "--version" ]; then echo v20.0.0; exit 0; fi\n'
        'echo "vite exploded" >&2\n'
        'exit 1\n',
        encoding='utf-8',
    )
    (project / 'fake-node').chmod(0o755)
    result = subprocess.run(
        [str(tofu_binary), 'ctl', '--project', str(project), 'prepare-frontend',
         '--parts', 'frontend'],
        env={**os.environ, 'TOFU_NODE': str(project / 'fake-node'), 'TOFU_DATA_LAYOUT': 'intree'},
        capture_output=True, text=True, timeout=30,
    )
    assert result.returncode == 1
    assert 'Frontend preflight failed' in result.stderr
    assert 'vite exploded' in result.stderr
    assert not (project / 'built').exists()


def test_tofu_ctl_prepare_frontend_relays_the_engine_decision(tofu_binary: Path, tmp_path: Path):
    project = _make_fake_project(tmp_path)
    package = project / 'serverctl_pkg'
    package.mkdir()
    (package / '__init__.py').write_text('', encoding='utf-8')
    (package / 'native_engine.py').write_text(
        'import sys\n'
        'print("TOFU_ENGINE_DECISION {\\"decision\\":\\"kept\\"}", file=sys.stderr)\n'
        'print("engine ready", file=sys.stderr)\n',
        encoding='utf-8',
    )
    result = subprocess.run(
        [str(tofu_binary), 'ctl', '--project', str(project), 'prepare-frontend',
         '--parts', 'storage-engine', '--operation', 'unit'],
        env={
            **os.environ,
            'TOFU_PERSONAL_STORAGE_BACKEND': 'tofudb',
            'TOFU_DATA_LAYOUT': 'intree',
        },
        capture_output=True, text=True, timeout=30,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert 'Frontend artifact is ready.' in result.stdout
    assert 'TOFU_ENGINE_DECISION {"decision":"kept"}' in result.stderr


def test_tofu_ctl_prepare_frontend_rejects_unknown_parts(tofu_binary: Path):
    result = subprocess.run(
        [str(tofu_binary), 'ctl', 'prepare-frontend', '--parts', 'nope'],
        capture_output=True, text=True, timeout=15,
    )
    assert result.returncode == 2
    assert 'invalid choice' in result.stderr


def test_shim_start_execs_tofu_without_a_python_child(tofu_binary: Path):
    project = REPO
    srv, port, recorded = _serve_mock_supervisor({
        ('GET', '/health'): (200, {'ok': True, 'projects': [os.path.realpath(project)]}),
        ('POST', '/start'): (200, {
            'ok': True, 'desired': 'running', 'observed': 'running',
            'running': True, 'liveness': True, 'ready': True,
            'pid': 4321, 'port': 15433, 'scheme': 'http',
        }),
    }, delay=0.5)
    try:
        process = subprocess.Popen(
            [sys.executable, str(REPO / 'serverctl.py'), 'start'],
            cwd=project,
            env=_shim_environment(tofu_binary, TOFU_SUPERVISOR_PORT=str(port)),
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        try:
            deadline = time.monotonic() + 5
            argv0 = ''
            while time.monotonic() < deadline and process.poll() is None:
                try:
                    cmdline = Path(f'/proc/{process.pid}/cmdline').read_bytes().decode('utf-8', 'replace')
                    argv0 = cmdline.split('\0', 1)[0]
                except OSError:
                    argv0 = ''
                if argv0.rsplit('/', 1)[-1] == 'tofu':
                    break
                time.sleep(0.02)
        finally:
            stdout, stderr = process.communicate(timeout=15)
        assert process.returncode == 0, stdout + stderr
        assert argv0.rsplit('/', 1)[-1] == 'tofu', argv0
        assert any(path.startswith('/start') for _, path, _ in recorded)
    finally:
        srv.shutdown()
