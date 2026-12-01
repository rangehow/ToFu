"""End-to-end smoke tests for the unified Rust `tofu` CLI binary (`packages/tofu-cli`).

Verifies `tofu version --json`, `tofu doctor --json`, fail-closed standalone
binary dispatch, and live `tofu ctl status` + `tofu doctor` against a real
in-process `tofu manager` supervisor.
"""
from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import sys
import time
import urllib.request

import pytest

from tests.server.rust_manager_parity.fake_project import build_project
from tests.support.owned_processes import retire_processes_under
from tofu_db._loopback import bind_ephemeral_loopback

pytestmark = pytest.mark.unit

REPO = Path(__file__).resolve().parents[2]
_OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))
_EXPECTED_BINARIES = (
    'tofu',
    'tofu-manager',
    'tofu-front-host',
    'tofu-sql-authority',
    'tofu-engine',
    'tofu-mcp-host',
    'tofu-channel-stdio-link',
    'tofu-node',
    'tofu-db',
    'tofu-xtask',
)


def _free_port() -> int:
    with socket.socket() as sock:
        bind_ephemeral_loopback(sock)
        return int(sock.getsockname()[1])


def _discover_cargo() -> str | None:
    found = shutil.which('cargo')
    if found:
        return found
    for home in (os.environ.get('CARGO_HOME'), str(Path.home() / '.cargo')):
        if home and (Path(home) / 'bin' / 'cargo').is_file():
            return str(Path(home) / 'bin' / 'cargo')
    return None


def _is_executable(path: Path) -> bool:
    return path.is_file() and os.access(path, os.X_OK)


@pytest.fixture(scope='module')
def tofu_binary(tmp_path_factory) -> Path:
    """Locate a prebuilt `tofu` binary or build `packages/tofu-cli` offline."""
    configured_manager = os.environ.get('TOFU_MANAGER_BINARY')
    if configured_manager and configured_manager != 'python':
        sibling = Path(configured_manager).with_name('tofu')
        if _is_executable(sibling):
            return sibling

    for candidate in (
        REPO / 'target' / 'debug' / 'tofu',
        REPO / 'target' / 'release' / 'tofu',
    ):
        if _is_executable(candidate):
            return candidate

    cargo = _discover_cargo()
    if cargo is None:
        pytest.skip('`tofu` binary not found and cargo is unavailable')

    target = tmp_path_factory.getbasetemp().parent / 'tofu-cli-target'
    subprocess.run(
        [cargo, 'build', '--locked', '--offline', '-p', 'tofu-cli', '--bin', 'tofu'],
        cwd=REPO,
        check=True,
        env={**os.environ, 'CARGO_TARGET_DIR': str(target)},
    )
    built = target / 'debug' / 'tofu'
    assert _is_executable(built), f'built binary missing at {built}'
    return built


def _scrubbed_env(root: Path) -> dict[str, str]:
    env = {name: os.environ[name] for name in ('PATH',) if name in os.environ}
    home, temporary = root / 'home', root / 'tmp'
    env.update({
        'HOME': str(home),
        'TMPDIR': str(temporary),
        'XDG_CACHE_HOME': str(home / '.cache'),
        'XDG_CONFIG_HOME': str(home / '.config'),
        'XDG_DATA_HOME': str(home / '.local' / 'share'),
        'XDG_STATE_HOME': str(home / '.local' / 'state'),
        'PYTHONPATH': str(REPO),
    })
    for key in ('HOME', 'TMPDIR', 'XDG_CACHE_HOME', 'XDG_CONFIG_HOME', 'XDG_DATA_HOME', 'XDG_STATE_HOME'):
        Path(env[key]).mkdir(mode=0o700, parents=True, exist_ok=True)
    return env


def test_tofu_version_json(tofu_binary: Path):
    expected_version = (REPO / 'VERSION').read_text(encoding='utf-8').strip()
    completed = subprocess.run(
        [str(tofu_binary), 'version', '--project', str(REPO), '--json'],
        cwd=REPO,
        capture_output=True,
        text=True,
        timeout=15,
        check=False,
    )
    assert completed.returncode == 0, completed.stderr
    payload = json.loads(completed.stdout)
    assert payload['binary'] == 'tofu'
    assert payload['crate'] == 'tofu-cli'
    assert payload['version'] == expected_version
    assert payload['supervisorProtocolVersion'] == 1
    names = {item['name'] for item in payload['binaries']}
    assert set(_EXPECTED_BINARIES).issubset(names)
    assert payload['binariesFound'] >= 1


def test_tofu_doctor_json_reports_offline_and_binary_inventory(tofu_binary: Path, tmp_path: Path):
    project = tmp_path / 'project'
    (project / 'data').mkdir(parents=True)
    (project / 'VERSION').write_text('0.19.4\n', encoding='utf-8')
    closed_port = _free_port()

    completed = subprocess.run(
        [
            str(tofu_binary),
            'doctor',
            '--project', str(project),
            '--supervisor-port', str(closed_port),
            '--port', str(closed_port),
            '--front-port', str(closed_port),
            '--json',
        ],
        cwd=project,
        env={**_scrubbed_env(tmp_path), 'TOFU_DATA_LAYOUT': 'intree'},
        capture_output=True,
        text=True,
        timeout=15,
        check=False,
    )
    assert completed.returncode == 1, (completed.returncode, completed.stdout, completed.stderr)
    report = json.loads(completed.stdout)
    assert report['mode'] == 'doctor'
    assert report['managerOnline'] is False
    assert report['healthy'] is False
    assert report['lock']['lockPresent'] is False
    assert report['storageLease']['held'] is False
    assert report['server']['apiHealth']['reachable'] is False
    assert report['server']['healthz']['reachable'] is False
    names = {item['name'] for item in report['binaries']}
    assert set(_EXPECTED_BINARIES).issubset(names)
    codes = {item['code'] for item in report['findings']}
    assert 'manager_offline' in codes


def test_tofu_ctl_status_and_doctor_against_real_tofu_manager(tofu_binary: Path, tmp_path: Path):
    if not sys.platform.startswith('linux'):
        pytest.skip('Linux process identity required')

    project = build_project(tmp_path)
    sup_port = _free_port()
    worker_port = _free_port()
    while worker_port == sup_port:
        worker_port = _free_port()

    base_env = _scrubbed_env(tmp_path)
    manager_env = {
        **base_env,
        'TOFU_SUPERVISOR_PROJECTS': str(project),
        'TOFU_SUPERVISOR_PORT': str(sup_port),
        'TOFU_SUPERVISOR_HOST': '127.0.0.1',
        'TOFU_SUPERVISOR_PYTHON': sys.executable,
        'TOFU_SUPERVISOR_OWNER_PID': str(os.getpid()),
        'PORT': str(worker_port),
        'TOFU_MANAGER_INTERVAL': '0.2',
        'TOFU_HEARTBEAT_DIR': str(tmp_path / 'hb'),
    }
    log_path = project / 'logs' / 'server-manager.log'
    with log_path.open('ab') as log_handle:
        process = subprocess.Popen(
            [str(tofu_binary), 'manager', '--source-root', os.path.realpath(REPO)],
            cwd=REPO,
            env=manager_env,
            stdin=subprocess.DEVNULL,
            stdout=log_handle,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
    try:
        deadline = time.monotonic() + 20.0
        health_payload = None
        while time.monotonic() < deadline:
            if process.poll() is not None:
                log_tail = log_path.read_text(encoding='utf-8', errors='replace')[-2000:]
                raise AssertionError(
                    f'`tofu manager` exited early ({process.returncode}):\n{log_tail}'
                )
            try:
                with _OPENER.open(f'http://127.0.0.1:{sup_port}/health', timeout=2.0) as resp:
                    if resp.status == 200:
                        health_payload = json.loads(resp.read().decode('utf-8'))
                        break
            except OSError:
                time.sleep(0.1)
        assert health_payload is not None and health_payload.get('ok') is True
        assert health_payload.get('implementation') == 'rust'

        # 1. `tofu ctl status --json` against the real in-process `tofu manager`
        ctl_status = subprocess.run(
            [
                str(tofu_binary),
                'ctl',
                'status',
                '--project', str(project),
                '--supervisor-port', str(sup_port),
                '--json',
            ],
            cwd=project,
            env=base_env,
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        assert ctl_status.returncode == 0, (ctl_status.stdout, ctl_status.stderr)
        status_json = json.loads(ctl_status.stdout)
        assert status_json['commandOk'] is True
        assert status_json['managerOnline'] is True
        assert status_json['desired'] == 'stopped'
        assert status_json['observed'] == 'stopped'
        assert status_json['supervisorProtocolVersion'] == 1

        # 2. `tofu doctor --json` against the same live `tofu manager`
        doctor = subprocess.run(
            [
                str(tofu_binary),
                'doctor',
                '--project', str(project),
                '--supervisor-port', str(sup_port),
                '--port', str(worker_port),
                '--front-port', str(worker_port),
                '--json',
            ],
            cwd=project,
            env={**base_env, 'TOFU_DATA_LAYOUT': 'intree'},
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        assert doctor.returncode == 0, (doctor.stdout, doctor.stderr)
        doctor_json = json.loads(doctor.stdout)
        assert doctor_json['healthy'] is True
        assert doctor_json['managerOnline'] is True
        assert doctor_json['managerGeneration']['implementation'] == 'rust'
        assert doctor_json['binariesFound'] >= 1
    finally:
        if process.poll() is None:
            process.send_signal(signal.SIGTERM)
            try:
                process.wait(timeout=15)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
        leftovers = retire_processes_under(tmp_path)
        assert leftovers == [], f'processes outlived the test: {leftovers}'


def test_tofu_dispatch_missing_binary_fails_closed(tofu_binary: Path, tmp_path: Path):
    project = tmp_path / 'empty-project'
    project.mkdir()
    completed = subprocess.run(
        [str(tofu_binary), 'xtask', '--help'],
        cwd=project,
        env={**_scrubbed_env(tmp_path), 'TOFU_PROJECT_PATH': str(project), 'PATH': ''},
        capture_output=True,
        text=True,
        timeout=15,
        check=False,
    )
    assert completed.returncode == 127
    assert 'tofu xtask' in completed.stderr
    assert 'tofu-xtask' in completed.stderr
    assert 'packages/tofu-xtask' in completed.stderr


def test_tofu_bootstrap_install_repair_and_status_page_subcommands(tofu_binary: Path, tmp_path: Path):
    for sub, expected in (
        ('bootstrap', 'normal managed startup'),
        ('install', 'Installer and pre-boot dependency subcommands'),
        ('repair', 'JavaScript (Wasmtime) native runtime'),
        ('status-page', 'loopback-only bootstrap status page'),
    ):
        res = subprocess.run(
            [str(tofu_binary), sub, '--help'],
            cwd=REPO, capture_output=True, text=True, timeout=15, check=False,
        )
        assert res.returncode == 0, (sub, res.stdout, res.stderr)
        assert expected in res.stdout, (sub, res.stdout)

    # Verify `tofu install deps-json` matches the bootstrap manifest.
    deps = subprocess.run(
        [str(tofu_binary), 'install', 'deps-json'],
        cwd=REPO, capture_output=True, text=True, timeout=15, check=False,
    )
    assert deps.returncode == 0, deps.stderr
    from bootstrap_pkg.install import _CONDA_PYTHON_DEPS
    assert json.loads(deps.stdout) == list(_CONDA_PYTHON_DEPS)
