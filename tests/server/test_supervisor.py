"""Tests for ``supervisor.py`` exec shim, ``supervisor.sh`` watchdog, and ``supervisor_protocol.py``.

Phase 2 cutover retired the Python supervisor HTTP daemon; Rust ``tofu-manager``
is the sole lifecycle manager (covered by ``packages/tofu-manager`` unit tests
and ``tests/server/rust_manager_parity/``). This module specifies:
  1. ``supervisor.py`` binary resolution, fail-closed errors, and ``os.execv``
     delegation into ``tofu-manager manager --source-root <checkout>``.
  2. ``supervisor_protocol.py`` client fingerprint, generation matching,
     refresh timeout/refusal/legacy compatibility, and production guardrails.
  3. ``supervisor.sh`` setsid/watchdog detachment, per-port PID ownership,
     owner-exit retirement, checkout-sentinel retirement, escalating fast-fail
     backoff, and fail-closed Rust binary discovery.
"""
from __future__ import annotations

import contextlib
import json
import os
from pathlib import Path
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import time
import urllib.request

import pytest

import server_manager
import supervisor
import supervisor_protocol

pytestmark = pytest.mark.unit

_REPO_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
_REAL_SUPERVISOR_SH = os.path.join(_REPO_ROOT, 'supervisor.sh')

_needs_bash_setsid = pytest.mark.skipif(
    shutil.which('bash') is None or shutil.which('setsid') is None,
    reason='requires bash + setsid (util-linux)',
)


def _write_fake_rust_manager(path: Path, tag: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(f'#!/bin/sh\nprintf "%s|%s\\n" "{tag}" "$*"\n', encoding='utf-8')
    os.chmod(path, 0o755)


def _clean_path_without_tofu_manager() -> str:
    return os.pathsep.join(
        entry for entry in os.environ.get('PATH', '').split(os.pathsep)
        if not (entry and os.path.isfile(os.path.join(entry, 'tofu-manager')))
    )


def _real_rust_manager_binary() -> Path | None:
    configured = os.environ.get('TOFU_MANAGER_BINARY', '').strip()
    if configured and configured != 'python':
        candidate = Path(configured)
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    for candidate in (
        Path(_REPO_ROOT) / 'target' / 'release' / 'tofu-manager',
        Path(_REPO_ROOT) / 'target' / 'debug' / 'tofu-manager',
        Path(_REPO_ROOT) / 'packages' / 'tofu-manager' / 'target' / 'release' / 'tofu-manager',
    ):
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    return None


# ── supervisor.py thin exec shim ──────────────────────────────────────────────

def test_supervisor_py_resolves_tofu_manager_precedence_and_fails_closed(tmp_path):
    base = tmp_path / 'checkout'
    base.mkdir()
    safe_path = _clean_path_without_tofu_manager()

    # 1. Missing binary fails closed with build hint.
    with pytest.raises(RuntimeError, match='cargo build --release -p tofu-manager'):
        supervisor.resolve_manager_binary(base, {'PATH': safe_path})

    # 2. Retired TOFU_MANAGER_BINARY=python fails closed explicitly.
    with pytest.raises(RuntimeError, match='retired in Phase 2'):
        supervisor.resolve_manager_binary(
            base, {'PATH': safe_path, 'TOFU_MANAGER_BINARY': 'python'})

    # 3. Non-existent explicit TOFU_MANAGER_BINARY fails closed.
    with pytest.raises(RuntimeError, match='cargo build --release -p tofu-manager'):
        supervisor.resolve_manager_binary(
            base, {'PATH': safe_path, 'TOFU_MANAGER_BINARY': str(tmp_path / 'missing')})

    # 4. PATH discovery works when no in-tree binary exists.
    path_bin_dir = tmp_path / 'path-bin'
    path_bin = path_bin_dir / 'tofu-manager'
    _write_fake_rust_manager(path_bin, 'path-rust')
    path_with_rust = f'{path_bin_dir}{os.pathsep}{safe_path}'
    assert supervisor.resolve_manager_binary(base, {'PATH': path_with_rust}) == str(path_bin)

    # 5. Crate-local release output beats PATH.
    crate_bin = base / 'packages' / 'tofu-manager' / 'target' / 'release' / 'tofu-manager'
    _write_fake_rust_manager(crate_bin, 'crate-rust')
    assert supervisor.resolve_manager_binary(base, {'PATH': path_with_rust}) == str(crate_bin)

    # 6. Workspace release output beats crate-local and PATH.
    workspace_bin = base / 'target' / 'release' / 'tofu-manager'
    _write_fake_rust_manager(workspace_bin, 'workspace-rust')
    assert supervisor.resolve_manager_binary(base, {'PATH': path_with_rust}) == str(workspace_bin)

    # 7. Explicit TOFU_MANAGER_BINARY override beats everything.
    explicit_bin = tmp_path / 'explicit-manager'
    _write_fake_rust_manager(explicit_bin, 'explicit-rust')
    assert supervisor.resolve_manager_binary(
        base, {'PATH': path_with_rust, 'TOFU_MANAGER_BINARY': str(explicit_bin)}
    ) == str(explicit_bin)


def test_supervisor_py_main_execs_tofu_manager_with_source_root(tmp_path, monkeypatch):
    fake_bin = tmp_path / 'tofu-manager'
    _write_fake_rust_manager(fake_bin, 'shim-exec')
    monkeypatch.setenv('TOFU_MANAGER_BINARY', str(fake_bin))

    res = subprocess.run(
        [sys.executable, str(Path(_REPO_ROOT) / 'supervisor.py')],
        cwd=_REPO_ROOT,
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert res.returncode == 0, res.stderr
    assert res.stdout.strip() == f'shim-exec|manager --source-root {Path(_REPO_ROOT).resolve()}'


def test_supervisor_py_main_exits_nonzero_when_binary_missing(tmp_path):
    proj = tmp_path / 'unbuilt'
    proj.mkdir()
    shutil.copy2(Path(_REPO_ROOT) / 'supervisor.py', proj / 'supervisor.py')
    env = {
        key: value for key, value in os.environ.items()
        if key != 'TOFU_MANAGER_BINARY'
    }
    env['PATH'] = _clean_path_without_tofu_manager()
    res = subprocess.run(
        [sys.executable, str(proj / 'supervisor.py')],
        cwd=proj,
        env=env,
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert res.returncode == 1
    assert 'cargo build --release -p tofu-manager' in res.stderr


@pytest.mark.serial
def test_supervisor_py_exec_shim_launches_real_rust_manager(tmp_path):
    """Running ``python3 supervisor.py`` seamlessly execs into Rust ``tofu-manager``."""
    binary = _real_rust_manager_binary()
    if binary is None:
        pytest.skip('Rust tofu-manager binary not built')
    project = tmp_path / 'project'
    (project / 'data').mkdir(parents=True)
    (project / 'logs').mkdir()
    with contextlib.closing(socket.socket()) as probe:
        probe.bind(('127.0.0.1', 0))
        port = probe.getsockname()[1]
    env = {
        **os.environ,
        'TOFU_MANAGER_BINARY': str(binary),
        'TOFU_SUPERVISOR_HOST': '127.0.0.1',
        'TOFU_SUPERVISOR_PORT': str(port),
        'TOFU_SUPERVISOR_PROJECTS': str(project),
        'TOFU_SUPERVISOR_PYTHON': sys.executable,
        'TOFU_SUPERVISOR_OWNER_PID': str(os.getpid()),
    }
    process = subprocess.Popen(
        [sys.executable, str(Path(_REPO_ROOT) / 'supervisor.py')],
        cwd=_REPO_ROOT,
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        start_new_session=True,
    )
    try:
        health = None
        deadline = time.monotonic() + 15.0
        while time.monotonic() < deadline:
            if process.poll() is not None:
                err = process.stderr.read().decode(errors='replace')
                pytest.fail(f'supervisor.py shim exited {process.returncode}: {err}')
            try:
                with urllib.request.urlopen(
                        f'http://127.0.0.1:{port}/health', timeout=2) as resp:
                    health = json.loads(resp.read())
                break
            except OSError:
                time.sleep(0.05)
        assert health is not None
        assert health['ok'] is True
        assert health['implementation'] == 'rust'
        assert health['managerPid'] == process.pid
    finally:
        if process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=5)
        process.stderr.close()


# ── supervisor_protocol.py client contracts ───────────────────────────────────

def test_supervisor_source_fingerprint_changes_with_dependency_content(tmp_path):
    for relative in supervisor_protocol.SUPERVISOR_SOURCE_FILES:
        path = tmp_path / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(f'# {relative}\n', encoding='utf-8')
    first = supervisor_protocol.supervisor_source_fingerprint(str(tmp_path))
    (tmp_path / 'runtime_guards.py').write_text('# updated\n', encoding='utf-8')
    second = supervisor_protocol.supervisor_source_fingerprint(str(tmp_path))
    assert first != second


def test_supervisor_generation_match_requires_loaded_source_root(tmp_path):
    for relative in supervisor_protocol.SUPERVISOR_SOURCE_FILES:
        path = tmp_path / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(f'# {relative}\n', encoding='utf-8')
    digest = supervisor_protocol.supervisor_source_fingerprint(str(tmp_path))
    health = {
        'ok': True,
        'projects': [os.path.realpath(tmp_path)],
        'sourceProjectPath': os.path.realpath(tmp_path),
        'sourceFingerprint': digest,
    }
    assert supervisor_protocol.supervisor_generation_matches(health, str(tmp_path))
    health['sourceProjectPath'] = '/tmp/other-checkout'
    assert not supervisor_protocol.supervisor_generation_matches(health, str(tmp_path))


def test_refresh_timeout_names_the_generation_the_manager_answers(tmp_path, monkeypatch):
    """A manager that answers with another generation is not reported as unreachable."""
    project = tmp_path / 'timeout-project'
    project.mkdir()
    answers = iter([supervisor_protocol.SupervisorRefreshError('[Errno 111] Connection refused')])

    def health(_base, path, body=None, *, timeout):
        if path == '/reload':
            return {'ok': True, 'reloading': True}
        try:
            raise next(answers)
        except StopIteration:
            return {'ok': True, 'projects': [str(project)], 'protocolVersion': 1,
                    'sourceFingerprint': 'f' * 64}

    first = [{'ok': True, 'projects': [str(project)], 'protocolVersion': 1,
              'sourceFingerprint': 'e' * 64}]
    monkeypatch.setattr(supervisor_protocol, 'request_supervisor_json',
                        lambda *a, **k: first.pop() if first else health(*a, **k))

    with pytest.raises(supervisor_protocol.SupervisorRefreshError) as refused:
        supervisor_protocol.refresh_supervisor(str(project), environment={}, timeout=1.0)

    assert 'refused' not in str(refused.value)
    assert 'ffffffffffff' in str(refused.value)


@pytest.mark.parametrize(('refusal', 'detail'), [
    ({'ok': False, 'httpStatus': 409, 'message': 'Supervisor reload is already in progress.'},
     'already in progress'),
    ({'ok': False, 'httpStatus': 403, 'message': 'Lifecycle control refused.'},
     'Lifecycle control refused'),
    (supervisor_protocol.SupervisorRefreshError('timed out'), 'timed out'),
])
def test_refresh_never_signals_a_manager_that_speaks_the_reload_protocol(
        tmp_path, monkeypatch, refusal, detail):
    project = tmp_path / 'protocol-project'
    project.mkdir()
    manager = subprocess.Popen(
        [sys.executable, '-c', 'import time; time.sleep(60)', 'supervisor.py'],
        cwd=project)
    try:
        health = {
            'ok': True, 'protocolVersion': supervisor_protocol.SUPERVISOR_PROTOCOL_VERSION,
            'managerPid': manager.pid, 'projects': [os.path.realpath(project)],
            'sourceFingerprint': '0' * 64,
        }

        def request(_base_url, path, body=None, *, timeout=5.0):
            if path == '/health':
                return dict(health)
            if isinstance(refusal, Exception):
                raise refusal
            return dict(refusal)

        monkeypatch.setattr(supervisor_protocol, 'request_supervisor_json', request)
        with pytest.raises(supervisor_protocol.SupervisorRefreshError, match=detail):
            supervisor_protocol.refresh_supervisor(
                str(project), environment={'TOFU_SUPERVISOR_PORT': '9'}, timeout=1.0)
        assert manager.poll() is None
    finally:
        manager.kill()
        manager.wait(timeout=5)


def test_refresh_retires_only_a_verified_pre_protocol_manager(tmp_path, monkeypatch):
    project = tmp_path / 'legacy-project'
    project.mkdir()
    legacy = subprocess.Popen(
        [sys.executable, '-c', 'import time; time.sleep(60)', 'supervisor.py'],
        cwd=project)
    try:
        health = {'ok': True, 'managerPid': legacy.pid,
                  'projects': [os.path.realpath(project)]}

        def request(_base_url, path, body=None, *, timeout=5.0):
            if path == '/health':
                return dict(health)
            return {'ok': False, 'error': 'not found', 'httpStatus': 404}

        monkeypatch.setattr(supervisor_protocol, 'request_supervisor_json', request)
        with pytest.raises(supervisor_protocol.SupervisorRefreshError, match='did not load'):
            supervisor_protocol.refresh_supervisor(
                str(project), environment={'TOFU_SUPERVISOR_PORT': '9'}, timeout=1.0)
        assert legacy.wait(timeout=5) == -signal.SIGTERM
    finally:
        if legacy.poll() is None:
            legacy.kill()
            legacy.wait(timeout=5)


@pytest.mark.parametrize('clean_environment', [False, True])
def test_test_client_refuses_production_restart_before_manager_refresh(monkeypatch, clean_environment):
    calls = []
    monkeypatch.setenv('PYTEST_CURRENT_TEST', 'test_restart')
    monkeypatch.setattr(supervisor_protocol, 'refresh_supervisor', lambda *a, **kw: calls.append('refresh'))
    monkeypatch.setattr(supervisor_protocol, 'request_supervisor_json', lambda *a, **kw: calls.append('request'))
    environment = {} if clean_environment else None
    with pytest.raises(supervisor_protocol.SupervisorRefreshError, match='production lifecycle refused'):
        supervisor_protocol.request_deferred_worker_restart(
            '/production/tofu', source='application-update', environment=environment)
    assert calls == []


# ── supervisor.sh setsid/watchdog & Rust binary discovery ─────────────────────

def _make_sh_project(tmp_path: Path, neuter_setsid: bool = False, install_stub_bin: bool = True) -> Path:
    """Copy supervisor.sh, sentinel supervisor.py, and an optional sleeping stub tofu-manager."""
    proj = tmp_path / 'shproj'
    proj.mkdir()
    (proj / 'data').mkdir()
    src = Path(_REAL_SUPERVISOR_SH).read_text(encoding='utf-8')
    # Disposable shell tests exercise the PID-owned fallback only. Their
    # status/stop paths must never consult or mutate the caller's user unit.
    src = src.replace('set -euo pipefail\n',
                      'set -euo pipefail\nsystemctl() { return 1; }\n', 1)
    if neuter_setsid:
        src = src.replace('setsid bash "$BASE_DIR/supervisor.sh"',
                          'bash "$BASE_DIR/supervisor.sh"')
    (proj / 'supervisor.sh').write_text(src, encoding='utf-8')
    os.chmod(proj / 'supervisor.sh', 0o755)
    # Checkout ownership sentinel watched by supervisor.sh and tofu-manager.
    (proj / 'supervisor.py').write_text('# sentinel\n', encoding='utf-8')
    if install_stub_bin:
        stub_bin = proj / 'target' / 'release' / 'tofu-manager'
        stub_bin.parent.mkdir(parents=True, exist_ok=True)
        stub_bin.write_text(
            f'#!{sys.executable}\n'
            'import os, time\n'
            "owner = int(os.environ.get('TOFU_SUPERVISOR_OWNER_PID', '0'))\n"
            'def owner_gone():\n'
            '    try:\n'
            '        os.kill(owner, 0)\n'
            '    except OSError:\n'
            '        return True\n'
            '    try:\n'
            "        with open(f'/proc/{owner}/stat') as handle:\n"
            "            return handle.read().rsplit(')', 1)[1].split()[0] in 'ZX'\n"
            '    except OSError:\n'
            '        return False\n'
            'deadline = time.monotonic() + 300\n'
            'while time.monotonic() < deadline:\n'
            '    if owner and owner_gone():\n'
            '        break\n'
            '    time.sleep(0.05)\n',
            encoding='utf-8',
        )
        os.chmod(stub_bin, 0o755)
    return proj


def _sh_env(proj: Path, **extra: str) -> dict[str, str]:
    env = {
        key: value for key, value in os.environ.items()
        if key != 'TOFU_MANAGER_BINARY'
    }
    env['TOFU_SUPERVISOR_PROJECTS'] = str(proj)
    env.update(extra)
    return env


def _read_pid(proj: Path) -> int | None:
    pf = proj / 'data' / 'supervisor.pid'
    if not pf.is_file():
        return None
    raw = pf.read_text(encoding='utf-8').strip()
    return int(raw) if raw.isdigit() else None


def _kill_group(pid: int | None) -> None:
    if not pid:
        return
    for sig in (signal.SIGTERM, signal.SIGKILL):
        try:
            os.killpg(pid, sig)
        except OSError:
            try:
                os.kill(pid, sig)
            except OSError:
                pass
        time.sleep(0.3)


@pytest.fixture()
def supervisor_owner_lease():
    """Per-test PID lease that also disappears on pytest worker death."""
    process = subprocess.Popen(
        [sys.executable, '-c', 'import sys; sys.stdin.buffer.read()'],
        stdin=subprocess.PIPE,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        yield str(process.pid)
    finally:
        if process.stdin is not None:
            try:
                process.stdin.close()
            except OSError:
                pass
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.terminate()
            process.wait(timeout=5)


@_needs_bash_setsid
def test_shell_fixture_never_reaches_the_users_systemctl(tmp_path):
    """Disposable watchdog controls own only their PID group, not a user unit."""
    proj = _make_sh_project(tmp_path, install_stub_bin=False)
    binaries = tmp_path / 'host-binaries'
    binaries.mkdir()
    trace = tmp_path / 'systemctl-calls'
    host_systemctl = binaries / 'systemctl'
    host_systemctl.write_text(
        '#!/bin/sh\n'
        f'printf "%s\\n" "$*" >> {shlex.quote(str(trace))}\n'
        'exit 0\n', encoding='utf-8')
    host_systemctl.chmod(0o755)
    env = _sh_env(proj, PATH=f'{binaries}{os.pathsep}{os.environ["PATH"]}')
    env.pop('BASH_ENV', None)
    env.pop('BASH_FUNC_systemctl%%', None)
    # status/stop must remain usable even when no tofu-manager binary is built.
    result = subprocess.run(
        ['bash', str(proj / 'supervisor.sh'), 'stop'], env=env,
        capture_output=True, text=True, timeout=30)
    assert result.returncode == 0, result.stderr
    assert not trace.exists(), 'a disposable fixture reached the host user unit'


@_needs_bash_setsid
@pytest.mark.serial
@pytest.mark.parametrize('launch_via_alias', [False, True])
def test_daemon_checkout_alias_preserves_lifecycle_ownership(
        tmp_path, supervisor_owner_lease, launch_via_alias):
    """A checkout alias must address the same watchdog, never a second owner."""
    proj = _make_sh_project(tmp_path)
    alias = tmp_path / 'checkout-alias'
    alias.symlink_to(proj, target_is_directory=True)
    launch_path, control_path = (alias, proj) if launch_via_alias else (proj, alias)
    env = _sh_env(
        proj,
        TOFU_SUPERVISOR_PYTHON=sys.executable,
        TOFU_SUPERVISOR_OWNER_PID=supervisor_owner_lease,
    )

    def invoke(path, command):
        return subprocess.run(
            ['bash', './supervisor.sh', command],
            cwd=path, env={**env, 'PWD': str(path)},
            capture_output=True, text=True, timeout=30)

    pid = None
    try:
        launched = invoke(launch_path, 'daemon')
        assert launched.returncode == 0, launched.stderr
        pid = _read_pid(proj)
        assert pid is not None

        status = invoke(control_path, 'status')
        assert f'RUNNING (pid={pid},' in status.stdout

        joined = invoke(control_path, 'daemon')
        assert joined.returncode == 0, joined.stderr
        assert _read_pid(proj) == pid

        stopped = invoke(control_path, 'stop')
        assert stopped.returncode == 0, stopped.stderr
        assert not (proj / 'data' / 'supervisor.pid').exists()
        assert not server_manager.pid_is_alive(pid)
        pid = None
    finally:
        _kill_group(pid)


@_needs_bash_setsid
@pytest.mark.serial
def test_daemon_watchdog_retires_after_explicit_owner_exits(tmp_path):
    """The self-healing shell must not restart an owner-retired manager."""
    proj = _make_sh_project(tmp_path)
    sh = str(proj / 'supervisor.sh')
    owner = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(300)'])
    env = _sh_env(proj, TOFU_SUPERVISOR_OWNER_PID=str(owner.pid))
    watchdog_pid = None
    try:
        launched = subprocess.run(
            ['bash', sh, 'daemon'], env=env, capture_output=True, text=True,
            timeout=30)
        assert launched.returncode == 0, launched.stderr
        watchdog_pid = _read_pid(proj)
        assert watchdog_pid is not None

        owner.terminate()
        owner.wait(timeout=5)
        deadline = time.monotonic() + 5.0
        while (server_manager.pid_is_alive(watchdog_pid)
               and time.monotonic() < deadline):
            time.sleep(0.05)
        assert not server_manager.pid_is_alive(watchdog_pid)
        assert not (proj / 'data' / 'supervisor.pid').exists()
        watchdog_pid = None
    finally:
        if owner.poll() is None:
            owner.kill()
            owner.wait(timeout=5)
        subprocess.run(
            ['bash', sh, 'stop'], env=env, capture_output=True, text=True,
            timeout=20)
        _kill_group(watchdog_pid)


def _supervisor_health(port: int) -> dict | None:
    try:
        with urllib.request.urlopen(f'http://127.0.0.1:{port}/health', timeout=5) as response:
            return json.loads(response.read())
    except (OSError, ValueError):
        return None


@_needs_bash_setsid
@pytest.mark.serial
def test_isolated_supervisor_from_the_same_checkout_never_overwrites_the_other_pid_entry(
        tmp_path, supervisor_owner_lease):
    """Each supervisor port owns its own PID entry and launch lock."""
    binary = _real_rust_manager_binary()
    if binary is None:
        pytest.skip('Rust tofu-manager binary not built')
    proj = _make_sh_project(tmp_path, install_stub_bin=False)
    for name in ('data', 'logs'):
        (proj / name).mkdir(exist_ok=True)
    ports = []
    for _ in range(2):
        with contextlib.closing(socket.socket()) as probe:
            probe.bind(('127.0.0.1', 0))
            ports.append(probe.getsockname()[1])
    first_port, second_port = ports
    base_env = {key: value for key, value in os.environ.items()
                if key not in ('TOFU_PROJECT_PATH', 'TOFU_SUPERVISOR_PORT', 'PORT')}
    base_env.update(
        TOFU_SUPERVISOR_PROJECTS=str(proj),
        TOFU_SUPERVISOR_HOST='127.0.0.1',
        TOFU_SUPERVISOR_PYTHON=sys.executable,
        TOFU_SUPERVISOR_OWNER_PID=supervisor_owner_lease,
        TOFU_MANAGER_BINARY=str(binary),
        TOFU_DATA_DIR=str(tmp_path / 'storage'),
        TOFU_HEARTBEAT_DIR=str(tmp_path / 'heartbeat'),
    )

    def shell(port, command):
        return subprocess.run(['bash', str(proj / 'supervisor.sh'), command], cwd=proj,
                              env={**base_env, 'TOFU_SUPERVISOR_PORT': str(port)},
                              capture_output=True, text=True, timeout=60)

    def entry(port):
        path = proj / 'data' / f'supervisor-{port}.pid'
        return int(path.read_text(encoding='utf-8')) if path.is_file() else None

    def wait_health(port):
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            health = _supervisor_health(port)
            if health is not None:
                return health
            time.sleep(0.1)
        raise AssertionError(f'supervisor on {port} never answered /health: '
                             + (proj / 'logs' / 'server-manager.log').read_text()[-3000:])

    first = second = None
    try:
        launched = shell(first_port, 'daemon')
        assert launched.returncode == 0, launched.stdout + launched.stderr
        first = entry(first_port)
        assert first is not None and server_manager.pid_is_alive(first)
        first_health = wait_health(first_port)
        assert first_health['implementation'] == 'rust'

        launched = shell(second_port, 'daemon')
        assert launched.returncode == 0, launched.stdout + launched.stderr
        second = entry(second_port)
        assert second is not None and second != first, 'the second port joined the first watchdog'
        assert entry(first_port) == first, 'the second supervisor overwrote the first PID entry'
        assert not (proj / 'data' / 'supervisor.pid').exists(), 'a non-default port wrote the default entry'
        assert wait_health(second_port)['managerPid'] != first_health['managerPid']

        assert f'RUNNING (pid={first},' in shell(first_port, 'status').stdout
        assert f'RUNNING (pid={second},' in shell(second_port, 'status').stdout

        stopped = shell(second_port, 'stop')
        assert stopped.returncode == 0, stopped.stdout + stopped.stderr
        assert not server_manager.pid_is_alive(second)
        second = None
        assert entry(first_port) == first and server_manager.pid_is_alive(first)
        assert _supervisor_health(first_port)['managerPid'] == first_health['managerPid']
        stopped = shell(first_port, 'stop')
        assert stopped.returncode == 0, stopped.stdout + stopped.stderr
        assert not server_manager.pid_is_alive(first)
        first = None
    finally:
        for port in ports:
            shell(port, 'stop')
        _kill_group(first)
        _kill_group(second)


@_needs_bash_setsid
@pytest.mark.serial
def test_the_default_supervisor_port_keeps_its_established_pid_entry(tmp_path, supervisor_owner_lease):
    """The durable default instance (port 15001) keeps ``data/supervisor.pid``."""
    proj = _make_sh_project(tmp_path)
    sh = str(proj / 'supervisor.sh')
    env = {key: value for key, value in _sh_env(proj).items() if key != 'TOFU_SUPERVISOR_PORT'}
    env.update(TOFU_SUPERVISOR_PYTHON=sys.executable,
               TOFU_SUPERVISOR_OWNER_PID=supervisor_owner_lease)
    isolated_env = {**env, 'TOFU_SUPERVISOR_PORT': '17412'}
    default_pid = isolated_pid = None
    try:
        launched = subprocess.run(['bash', sh, 'daemon'], env=env, capture_output=True, text=True,
                                  timeout=30)
        assert launched.returncode == 0, launched.stderr
        default_pid = _read_pid(proj)
        assert default_pid is not None
        launched = subprocess.run(['bash', sh, 'daemon'], env=isolated_env, capture_output=True,
                                  text=True, timeout=30)
        assert launched.returncode == 0, launched.stderr
        isolated_pid = int((proj / 'data' / 'supervisor-17412.pid').read_text(encoding='utf-8'))
        assert isolated_pid != default_pid and _read_pid(proj) == default_pid
        assert subprocess.run(['bash', sh, 'stop'], env=isolated_env, capture_output=True,
                              text=True, timeout=30).returncode == 0
        assert not server_manager.pid_is_alive(isolated_pid)
        isolated_pid = None
        assert _read_pid(proj) == default_pid and server_manager.pid_is_alive(default_pid)
        refused = subprocess.run(['bash', sh, 'status'], env={**env, 'TOFU_SUPERVISOR_PORT': '../x'},
                                 capture_output=True, text=True, timeout=30)
        assert refused.returncode != 0 and 'TOFU_SUPERVISOR_PORT' in refused.stderr
    finally:
        for environment in (isolated_env, env):
            subprocess.run(['bash', sh, 'stop'], env=environment, capture_output=True, text=True,
                           timeout=30)
        _kill_group(default_pid)
        _kill_group(isolated_pid)


@_needs_bash_setsid
@pytest.mark.serial
def test_daemon_watchdog_retires_when_its_owner_exits_unreaped(tmp_path):
    """``kill -0`` still reaches an exited owner its parent has not reaped."""
    proj = _make_sh_project(tmp_path)
    sh = str(proj / 'supervisor.sh')
    owner = subprocess.Popen(
        [sys.executable, '-c', 'import sys; sys.stdin.buffer.read()'],
        stdin=subprocess.PIPE)
    env = _sh_env(proj, TOFU_SUPERVISOR_OWNER_PID=str(owner.pid))
    watchdog_pid = None
    try:
        launched = subprocess.run(
            ['bash', sh, 'daemon'], env=env, capture_output=True, text=True,
            timeout=30)
        assert launched.returncode == 0, launched.stderr
        watchdog_pid = _read_pid(proj)
        assert watchdog_pid is not None

        owner.stdin.close()
        deadline = time.monotonic() + 10.0
        while open(f'/proc/{owner.pid}/stat').read().rsplit(')', 1)[1].split()[0] != 'Z':
            assert time.monotonic() < deadline, 'owner never exited'
            time.sleep(0.02)
        deadline = time.monotonic() + 10.0
        while (server_manager.pid_is_alive(watchdog_pid)
               and time.monotonic() < deadline):
            time.sleep(0.05)
        assert not server_manager.pid_is_alive(watchdog_pid)
        assert not (proj / 'data' / 'supervisor.pid').exists()
        assert 'configured owner disappeared' in (
            proj / 'logs' / 'server-manager.log').read_text(encoding='utf-8')
        watchdog_pid = None
    finally:
        owner.wait(timeout=5)
        subprocess.run(
            ['bash', sh, 'stop'], env=env, capture_output=True, text=True,
            timeout=20)
        _kill_group(watchdog_pid)


@_needs_bash_setsid
@pytest.mark.serial
def test_daemon_launches_detached_session_leader_with_pidfile(
        tmp_path, supervisor_owner_lease):
    proj = _make_sh_project(tmp_path)
    sh = str(proj / 'supervisor.sh')
    env = _sh_env(proj, TOFU_SUPERVISOR_OWNER_PID=supervisor_owner_lease)
    pid = None
    inherited_read_fd, inherited_write_fd = os.pipe()
    os.set_inheritable(inherited_read_fd, True)
    inherited_target = os.readlink(f'/proc/self/fd/{inherited_read_fd}')
    try:
        res = subprocess.run(['bash', sh, 'daemon'], env=env,
                             capture_output=True, text=True, timeout=30,
                             pass_fds=(inherited_read_fd,))
        assert res.returncode == 0, res.stderr
        pid = _read_pid(proj)
        assert pid is not None, f'no PID file written; stdout={res.stdout}'
        os.kill(pid, 0)
        assert os.getsid(pid) == pid, 'watchdog is not a detached session leader'
        watchdog_fd_targets = {
            os.readlink(entry.path)
            for entry in os.scandir(f'/proc/{pid}/fd')
        }
        assert inherited_target not in watchdog_fd_targets, (
            'detached watchdog retained a caller-owned control descriptor')

        st = subprocess.run(['bash', sh, 'status'], env=env,
                            capture_output=True, text=True, timeout=15)
        assert 'RUNNING' in st.stdout

        sp = subprocess.run(['bash', sh, 'stop'], env=env,
                            capture_output=True, text=True, timeout=30)
        assert sp.returncode == 0, sp.stderr
        time.sleep(0.5)
        assert not (proj / 'data' / 'supervisor.pid').is_file()
        with pytest.raises(OSError):
            os.kill(pid, 0)
        pid = None
    finally:
        os.close(inherited_read_fd)
        os.close(inherited_write_fd)
        _kill_group(pid)


@_needs_bash_setsid
@pytest.mark.serial
def test_daemon_identity_ignores_the_callers_terminal_width(
        tmp_path, supervisor_owner_lease):
    wide_parent = tmp_path / ('wide-checkout-' + 'w' * 80)
    wide_parent.mkdir()
    proj = _make_sh_project(wide_parent)
    sh = str(proj / 'supervisor.sh')
    assert len(f'bash {sh} __watchdog__') > 80
    env = _sh_env(proj, COLUMNS='80', TOFU_SUPERVISOR_OWNER_PID=supervisor_owner_lease)

    def invoke(command):
        return subprocess.run(
            ['bash', sh, command], env=env, capture_output=True, text=True,
            timeout=30)

    pid = None
    try:
        launched = invoke('daemon')
        assert launched.returncode == 0, launched.stderr
        pid = _read_pid(proj)
        assert pid is not None

        joined = invoke('daemon')
        assert joined.returncode == 0, joined.stderr
        assert _read_pid(proj) == pid

        assert f'RUNNING (pid={pid},' in invoke('status').stdout

        stopped = invoke('stop')
        assert stopped.returncode == 0, stopped.stderr
        assert not (proj / 'data' / 'supervisor.pid').exists()
        assert not server_manager.pid_is_alive(pid)
        pid = None
    finally:
        _kill_group(pid)


@_needs_bash_setsid
@pytest.mark.serial
def test_setsid_is_load_bearing_neuter(tmp_path, supervisor_owner_lease):
    proj = _make_sh_project(tmp_path, neuter_setsid=True)
    sh = str(proj / 'supervisor.sh')
    env = _sh_env(proj, TOFU_SUPERVISOR_OWNER_PID=supervisor_owner_lease)
    pid = None
    try:
        subprocess.run(['bash', sh, 'daemon'], env=env,
                       capture_output=True, text=True, timeout=30)
        pid = _read_pid(proj)
        assert pid is not None
        os.kill(pid, 0)
        assert os.getsid(pid) != pid, (
            'expected non-detached watchdog when setsid is stripped')
    finally:
        _kill_group(pid)


def _run_watchdog_with_fastfail(
        tmp_path: Path, owner_pid: str, neuter_backoff: bool = False):
    from lib.project_mod.process_group import (
        group_has_live_members, retire_process_group,
    )

    proj = _make_sh_project(tmp_path, install_stub_bin=False)
    sh = proj / 'supervisor.sh'
    if neuter_backoff:
        src = sh.read_text(encoding='utf-8')
        neutered = src.replace(
            '_backoff=$(( _backoff * 2 ))', '_backoff="$_backoff"', 1)
        assert neutered != src, 'escalation fault injection did not apply'
        sh.write_text(neutered, encoding='utf-8')
    launches = proj / 'launches.log'
    failing_bin = proj / 'target' / 'release' / 'tofu-manager'
    failing_bin.parent.mkdir(parents=True, exist_ok=True)
    failing_bin.write_text(
        f'#!{sys.executable}\n'
        'import sys\n'
        f'with open({str(launches)!r}, "a") as log:\n'
        '    log.write("x\\n")\n'
        'sys.exit(1)\n',
        encoding='utf-8',
    )
    os.chmod(failing_bin, 0o755)
    clock = proj / 'watchdog-test-clock.sh'
    clock.write_text(r'''
_watchdog_test_now=0
date() {
    [[ "$#" -eq 1 && "$1" == '+%s' ]] || return 1
    printf '%s\n' "$_watchdog_test_now"
}
sleep() {
    printf '__test_backoff__ %s %s\n' "$1" "$_watchdog_test_now"
    local advance
    IFS= read -r advance || return 1
    [[ "$advance" == "$1" ]] || return 1
    _watchdog_test_now=$(( _watchdog_test_now + advance ))
}
''', encoding='utf-8')
    env = _sh_env(
        proj,
        BASH_ENV=str(clock),
        TOFU_SUPERVISOR_PYTHON=sys.executable,
        TOFU_SUPERVISOR_OWNER_PID=owner_pid,
    )
    p = subprocess.Popen(
        ['bash', str(sh), '__watchdog__'], cwd=proj, env=env,
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        text=True, start_new_session=True,
    )
    backoffs = []
    elapsed = 0

    def join_leader(timeout):
        p.stdin.close()
        return p.wait(timeout=timeout)

    try:
        for line in p.stdout:
            if not line.startswith('__test_backoff__ '):
                continue
            _, requested, now = line.split()
            seconds = int(requested)
            assert seconds > 0
            assert int(now) == elapsed, 'sleep did not advance the owned clock'
            assert _read_pid(proj) == p.pid
            backoffs.append(seconds)
            if elapsed + seconds >= 15:
                break
            elapsed += seconds
            p.stdin.write(f'{seconds}\n')
            p.stdin.flush()
    finally:
        try:
            retire_process_group(p.pid, wait_leader=join_leader)
        finally:
            p.stdin.close()
            p.stdout.close()
    assert p.returncode == 0, 'watchdog did not stop cooperatively'
    assert not group_has_live_members(p.pid), 'owned watchdog group survived'
    assert _read_pid(proj) is None, 'watchdog did not retire its PID file'
    with launches.open(encoding='utf-8') as log:
        n = sum(1 for _ in log)
    assert n == len(backoffs), 'sleep requests must follow actual completed children'
    return n, backoffs


@_needs_bash_setsid
def test_watchdog_backs_off_on_persistent_fast_fail(
        tmp_path, supervisor_owner_lease):
    n, backoffs = _run_watchdog_with_fastfail(
        tmp_path, supervisor_owner_lease, neuter_backoff=False)
    assert backoffs == [2, 4, 8, 16]
    assert 1 <= n <= 4, f'expected escalating backoff to cap launches (got {n})'


@_needs_bash_setsid
def test_backoff_escalation_is_load_bearing_neuter(
        tmp_path, supervisor_owner_lease):
    n_fixed, backoffs = _run_watchdog_with_fastfail(
        tmp_path, supervisor_owner_lease, neuter_backoff=True)
    assert backoffs == [2] * 8
    assert n_fixed >= 5


@_needs_bash_setsid
def test_supervisor_sh_requires_rust_manager_and_honors_overrides(tmp_path):
    """supervisor.sh runs Rust tofu-manager exclusively, honors explicit overrides,
    and fails closed when no binary exists or TOFU_MANAGER_BINARY=python is set."""
    proj = _make_sh_project(tmp_path, install_stub_bin=False)
    sh = str(proj / 'supervisor.sh')
    resolved = str(proj.resolve())
    safe_path = _clean_path_without_tofu_manager()
    base_env = _sh_env(proj, TOFU_SUPERVISOR_PYTHON=sys.executable, PATH=safe_path)

    def run_raw(extra_env=None):
        env = dict(base_env)
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            ['bash', sh, 'run'], cwd=proj, env=env,
            capture_output=True, text=True, timeout=15)

    def run_ok(extra_env=None):
        res = run_raw(extra_env)
        assert res.returncode == 0, res.stderr
        return res.stdout.strip()

    # 1. Fresh unbuilt checkout (no binary on disk or PATH) -> fails closed.
    missing = run_raw()
    assert missing.returncode != 0
    assert 'cargo build --release -p tofu-manager' in missing.stderr

    # 2. Installed tofu-manager on PATH -> auto-discovered.
    path_bin_dir = tmp_path / 'path-bin'
    _write_fake_rust_manager(path_bin_dir / 'tofu-manager', 'path-rust')
    path_with_rust = f'{path_bin_dir}{os.pathsep}{safe_path}'
    assert run_ok({'PATH': path_with_rust}) == f'path-rust|manager --source-root {resolved}'

    # 3. Crate-local target/release/tofu-manager takes precedence over PATH.
    crate_bin = proj / 'packages' / 'tofu-manager' / 'target' / 'release' / 'tofu-manager'
    _write_fake_rust_manager(crate_bin, 'crate-release-rust')
    assert run_ok({'PATH': path_with_rust}) == (
        f'crate-release-rust|manager --source-root {resolved}'
    )

    # 4. Workspace target/release/tofu-manager takes precedence over crate-local and PATH.
    workspace_bin = proj / 'target' / 'release' / 'tofu-manager'
    _write_fake_rust_manager(workspace_bin, 'workspace-release-rust')
    assert run_ok({'PATH': path_with_rust}) == (
        f'workspace-release-rust|manager --source-root {resolved}'
    )

    # 5. Explicit TOFU_MANAGER_BINARY=<path> overrides auto-discovery.
    custom_bin = tmp_path / 'custom-manager'
    _write_fake_rust_manager(custom_bin, 'explicit-rust')
    assert run_ok({'PATH': path_with_rust, 'TOFU_MANAGER_BINARY': str(custom_bin)}) == (
        f'explicit-rust|manager --source-root {resolved}'
    )

    # 6. TOFU_MANAGER_BINARY=python is rejected (Python supervisor daemon retired).
    retired = run_raw({'PATH': path_with_rust, 'TOFU_MANAGER_BINARY': 'python'})
    assert retired.returncode != 0
    assert 'retired in Phase 2' in retired.stderr


@_needs_bash_setsid
@pytest.mark.serial
def test_supervisor_sh_watchdog_retires_rust_manager_when_checkout_sentinel_disappears(
        tmp_path, supervisor_owner_lease):
    """Watchdog checkout-ownership retirement fires when the supervisor.py sentinel disappears."""
    proj = _make_sh_project(tmp_path, install_stub_bin=False)
    sh = str(proj / 'supervisor.sh')
    rust_bin = proj / 'target' / 'release' / 'tofu-manager'
    marker = proj / 'rust-argv.txt'
    rust_bin.parent.mkdir(parents=True, exist_ok=True)
    rust_bin.write_text(
        '#!/bin/sh\n'
        f'printf "%s\\n" "$*" > "{marker}"\n'
        f'while [ -f "{proj / "supervisor.py"}" ]; do sleep 0.05; done\n'
        'exit 0\n',
        encoding='utf-8',
    )
    os.chmod(rust_bin, 0o755)
    env = _sh_env(
        proj,
        TOFU_SUPERVISOR_PYTHON=sys.executable,
        TOFU_SUPERVISOR_OWNER_PID=supervisor_owner_lease,
    )
    pid = None
    try:
        res = subprocess.run(
            ['bash', sh, 'daemon'], cwd=proj, env=env,
            capture_output=True, text=True, timeout=30)
        assert res.returncode == 0, res.stderr
        pid = _read_pid(proj)
        assert pid is not None
        deadline = time.monotonic() + 5.0
        while not marker.is_file() and time.monotonic() < deadline:
            time.sleep(0.05)
        assert marker.read_text(encoding='utf-8').strip() == (
            f'manager --source-root {proj.resolve()}'
        )

        (proj / 'supervisor.py').unlink()
        deadline = time.monotonic() + 10.0
        while server_manager.pid_is_alive(pid) and time.monotonic() < deadline:
            time.sleep(0.05)
        assert not server_manager.pid_is_alive(pid)
        assert not (proj / 'data' / 'supervisor.pid').exists()
        assert 'source checkout disappeared' in (
            proj / 'logs' / 'server-manager.log').read_text(encoding='utf-8')
        pid = None
    finally:
        subprocess.run(['bash', sh, 'stop'], cwd=proj, env=env,
                       capture_output=True, text=True, timeout=20)
        _kill_group(pid)
