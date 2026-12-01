"""Rust tofu-manager optional front-door topology lifecycle verification.

Verifies `packages/tofu-manager/src/front_door.rs`:
- Explicit activation via `TOFU_FRONT_LISTEN` (no new unregistered env knobs);
- Front-door child startup, `/healthz` readiness probe, and `frontDoor` status;
- `TOFU_BEHIND_TRUSTED_PROXY=1` forwarding when `TOFU_FRONT_PROXY_SECRET` is set;
- Automatic monitor recovery if the front-door child exits unexpectedly;
- Clean replacement of both worker and front door on `/restart`;
- Pre-commit refusal when front-door config is invalid (live worker kept);
- Clean teardown of both worker and front door on `/stop` and owner exit.
"""
from __future__ import annotations

import json
import os
import signal
import subprocess
import sys
import urllib.request
from pathlib import Path

import pytest

from tests.server.rust_manager_parity.conftest import (
    ManagerHarness,
    REPO,
    WAIT_SECONDS,
    _launch_argv,
    _scrubbed_environment,
    free_port,
    pid_alive,
    wait_for,
)
from tests.server.rust_manager_parity.fake_project import build_project
from tests.support.owned_processes import retire_processes_under

pytestmark = pytest.mark.api


def _write_fake_front_door(project: Path) -> Path:
    binary = project / 'target' / 'debug' / 'tofu-front-host'
    binary.parent.mkdir(parents=True, exist_ok=True)
    binary.write_text(
        f"""#!{sys.executable}
import http.server, json, os, signal, urllib.request

listen = os.environ['TOFU_FRONT_LISTEN']
upstream = os.environ['TOFU_FRONT_UPSTREAM'].rstrip('/')
host, port_s = listen.rsplit(':', 1)
port = int(port_s)

env_path = os.path.join(os.getcwd(), 'env-front-door.json')
with open(env_path, 'w', encoding='utf-8') as f:
    json.dump(dict(os.environ), f)

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == '/healthz':
            body = json.dumps({{'ok': True, 'service': 'tofu-front-host', 'pid': os.getpid()}}).encode()
            self.send_response(200)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        with urllib.request.urlopen(upstream + self.path, timeout=5) as resp:
            data = resp.read()
            self.send_response(resp.status)
            self.send_header('Content-Type', resp.headers.get('Content-Type', 'application/json'))
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            self.wfile.write(data)
    def log_message(self, fmt, *args):
        pass

server = http.server.HTTPServer((host, port), Handler)
def _stop(signum, frame):
    raise SystemExit(0)
signal.signal(signal.SIGTERM, _stop)
signal.signal(signal.SIGINT, _stop)
try:
    server.serve_forever(poll_interval=0.05)
except SystemExit:
    server.server_close()
""",
        encoding='utf-8',
    )
    binary.chmod(0o755)
    return binary


def _healthz(port: int) -> dict | None:
    try:
        with urllib.request.urlopen(f'http://127.0.0.1:{port}/healthz', timeout=2) as resp:
            if resp.status == 200:
                return json.loads(resp.read())
    except OSError:
        return None
    return None


def _launch_rust_manager(
    tmp_path: Path,
    *,
    front_port: int,
    owner_pid: int | None = None,
    extra_env: dict[str, str] | None = None,
    install_front_door: bool = True,
) -> tuple[ManagerHarness, Path, int]:
    if not sys.platform.startswith('linux'):
        pytest.skip('Linux process identity required')
    argv = _launch_argv('rust', REPO)
    project = build_project(tmp_path)
    if install_front_door:
        _write_fake_front_door(project)
    port, worker_port = free_port(), free_port()
    while worker_port in (port, front_port):
        worker_port = free_port()
    env = {
        **_scrubbed_environment(tmp_path),
        'TOFU_SUPERVISOR_PROJECTS': str(project),
        'TOFU_SUPERVISOR_PORT': str(port),
        'TOFU_SUPERVISOR_HOST': '127.0.0.1',
        'TOFU_SUPERVISOR_PYTHON': sys.executable,
        'TOFU_SUPERVISOR_OWNER_PID': str(owner_pid or os.getpid()),
        'PORT': str(worker_port),
        'TOFU_MANAGER_INTERVAL': '0.2',
        'TOFU_HEARTBEAT_DIR': str(tmp_path / 'hb'),
        'TOFU_FRONT_LISTEN': f'127.0.0.1:{front_port}',
        'TOFU_FRONT_PROXY_SECRET': 'front-door-parity-secret',
        **(extra_env or {}),
    }
    log_path = project / 'logs' / 'server-manager.log'
    with log_path.open('ab') as log:
        proc = subprocess.Popen(
            argv, cwd=REPO, env=env, stdin=subprocess.DEVNULL,
            stdout=log, stderr=subprocess.STDOUT, start_new_session=True,
        )
    harness = ManagerHarness('rust', project, port, worker_port, proc)

    def healthy():
        if proc.poll() is not None:
            raise AssertionError(
                f'rust manager exited {proc.returncode}:\n{harness.log_text()[-4000:]}'
            )
        try:
            code, payload = harness.get('/health', timeout=5)
        except OSError:
            return None
        return payload if code == 200 and payload.get('ok') is True else None

    wait_for(healthy, 'rust manager /health')
    return harness, project, front_port


def _cleanup(harness: ManagerHarness, tmp_path: Path) -> None:
    if harness.process.poll() is None:
        try:
            harness.control('stop')
        except OSError:
            pass
        harness.process.send_signal(signal.SIGTERM)
        try:
            harness.process.wait(timeout=WAIT_SECONDS)
        except subprocess.TimeoutExpired:
            harness.process.kill()
            harness.process.wait()
    leftovers = retire_processes_under(tmp_path)
    assert leftovers == [], f'processes outlived front-door test: {leftovers}'


def test_front_door_startup_probe_recovery_restart_and_stop(tmp_path):
    front_port = free_port()
    harness, project, front_port = _launch_rust_manager(tmp_path, front_port=front_port)
    try:
        first = harness.start_serving()
        fd = first.get('frontDoor')
        assert isinstance(fd, dict) and fd.get('enabled') is True, first
        assert fd.get('running') is True and fd.get('ready') is True, fd
        assert fd.get('listen') == f'127.0.0.1:{front_port}'
        first_fd_pid = fd['pid']
        assert isinstance(first_fd_pid, int) and pid_alive(first_fd_pid)

        # /healthz answers directly and proxies /api/health to the worker.
        hz = _healthz(front_port)
        assert hz and hz['ok'] is True and hz['service'] == 'tofu-front-host'
        with urllib.request.urlopen(f'http://127.0.0.1:{front_port}/api/health', timeout=5) as resp:
            assert json.loads(resp.read())['pid'] == first['pid']

        # Worker received TOFU_BEHIND_TRUSTED_PROXY=1 because TOFU_FRONT_PROXY_SECRET was set.
        raw_env = Path(f'/proc/{first["pid"]}/environ').read_bytes().split(b'\0')
        worker_proc_env = dict(
            item.decode('utf-8', errors='replace').split('=', 1)
            for item in raw_env if b'=' in item
        )
        assert worker_proc_env.get('TOFU_BEHIND_TRUSTED_PROXY') == '1'
        assert worker_proc_env.get('TOFU_FRONT_PROXY_SECRET') == 'front-door-parity-secret'
        fd_env = json.loads((project / 'env-front-door.json').read_text(encoding='utf-8'))
        assert fd_env['TOFU_FRONT_UPSTREAM'] == f'http://127.0.0.1:{harness.worker_port}'
        assert fd_env['TOFU_FRONT_PROXY_SECRET'] == 'front-door-parity-secret'

        # Unexpected front-door crash -> monitor automatically replaces it.
        os.kill(first_fd_pid, signal.SIGKILL)
        wait_for(lambda: not pid_alive(first_fd_pid), 'killed front door to exit')
        recovered = wait_for(
            lambda: (st := harness.status(probe=True)).get('frontDoor', {}).get('ready') is True
            and st['frontDoor'].get('pid') != first_fd_pid and st['frontDoor'],
            'front door auto-recovery',
        )
        recovered_pid = recovered['pid']
        assert pid_alive(recovered_pid)

        # Restart replaces both worker and front door cleanly.
        code, restarted = harness.control('restart')
        assert code == 200 and restarted.get('ok') is True, (code, restarted)
        second = harness.wait_serving(other_than=first['pid'])
        second_fd_pid = second['frontDoor']['pid']
        assert second_fd_pid != recovered_pid and not pid_alive(recovered_pid)
        assert pid_alive(second_fd_pid)
        assert _healthz(front_port) is not None

        # Pre-commit refusal: invalid TOFU_FRONT_LISTEN in .env refuses restart without killing live worker.
        (project / '.env').write_text('TOFU_FRONT_LISTEN=not-an-address\n', encoding='utf-8')
        code, refused = harness.control('restart')
        assert refused.get('ok') is False, (code, refused)
        assert 'TOFU_FRONT_LISTEN' in refused.get('message', '')
        still_live = harness.status(probe=True)
        assert still_live['pid'] == second['pid'] and still_live['ready'] is True
        (project / '.env').unlink()

        # Stop cleanly tears down both worker and front door.
        code, stopped = harness.control('stop')
        assert code == 200 and stopped.get('ok') is True, (code, stopped)
        wait_for(lambda: not pid_alive(second_fd_pid), 'front door stopped on /stop')
        assert _healthz(front_port) is None
    finally:
        _cleanup(harness, tmp_path)


def test_front_door_tears_down_on_owner_exit(tmp_path):
    front_port = free_port()
    owner = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'])
    harness = None
    try:
        harness, _project, front_port = _launch_rust_manager(
            tmp_path, front_port=front_port, owner_pid=owner.pid,
        )
        serving = harness.start_serving()
        fd_pid = serving['frontDoor']['pid']
        worker_pid = serving['pid']
        assert pid_alive(fd_pid) and pid_alive(worker_pid)

        owner.terminate()
        owner.wait(timeout=10)

        wait_for(lambda: harness.process.poll() is not None, 'manager exit after owner exit')
        wait_for(lambda: not pid_alive(fd_pid), 'front door teardown after owner exit')
        wait_for(lambda: not pid_alive(worker_pid), 'worker teardown after owner exit')
        assert _healthz(front_port) is None
    finally:
        if owner.poll() is None:
            owner.kill()
            owner.wait()
        if harness is not None:
            _cleanup(harness, tmp_path)
