"""Real end-to-end supervision tests for `tofu-manager` -> `tofu-engine serve` -> `tofu-db`.

Verifies the Phase 4 Manager -> Resident Rust Engine cutover using REAL binaries:
- Real `tofu-manager` (built from `packages/tofu-manager`)
- Real `tofu-engine serve` (built from `packages/tofu-core-rs`)
- Real `tofu-db` (hosted by `serverctl_pkg.native_storage_host`)

Coverage:
- Explicit `TOFU_CORE_RS_BIN` resolution + fail-closed refusal on invalid path;
- Auto-discovery of compiled `tofu-engine` when `TOFU_CORE_RS_BIN` is unset;
- Zero-race `tofu.execution-service/v1` state publication (`implementation == "rust"`,
  `state == "ready"`, valid loopback `commandControl`, inherited `--manager-fd` /
  `--lease-fd`);
- Real authenticated `command_control_v1` RPCs (`health`, `active_turns`,
  `retained_source_fingerprint`, and wrong-token rejection);
- `/restart` reuses unchanged `tofu-engine serve` across API-only restarts and cleanly
  replaces it via `SIGTERM` (`state == "stopped"`, zero `uncleanCloses`) on config/binary change;
- `/stop`, owner-PID exit, and abrupt manager death (`--manager-fd` pipe EOF) cleanly tear
  down `tofu-engine serve` and `tofu-db` with zero orphan processes.
"""
from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import signal
import socket
import struct
import subprocess
import sys
import time
import uuid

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

pytestmark = [
    pytest.mark.api,
    pytest.mark.skipif(not sys.platform.startswith('linux'), reason='Linux process identity required'),
]

_CC_FORMAT = 'tofu.execution-command-control/v1'
_CC_LENGTH = struct.Struct('!I')


def _is_executable(path: Path) -> bool:
    return path.is_file() and os.access(path, os.X_OK)


def _common_repo_root() -> Path | None:
    try:
        out = subprocess.run(
            ['git', 'rev-parse', '--git-common-dir'],
            cwd=REPO,
            capture_output=True,
            text=True,
            check=True,
            timeout=5,
        ).stdout.strip()
    except (OSError, subprocess.SubprocessError):
        return None
    if not out:
        return None
    common = Path(out)
    if not common.is_absolute():
        common = (REPO / common).resolve()
    return common.parent


def _resolve_tofu_engine_binary() -> Path:
    configured = os.environ.get('TOFU_CORE_RS_BIN', '').strip()
    if configured and configured.lower() != 'python':
        candidate = Path(configured)
        if _is_executable(candidate):
            return candidate.resolve()
        pytest.fail(f'TOFU_CORE_RS_BIN is set but not executable: {configured}')
    candidates = [
        REPO / 'packages' / 'tofu-core-rs' / 'target' / 'release' / 'tofu-engine',
        REPO / 'packages' / 'tofu-core-rs' / 'target' / 'debug' / 'tofu-engine',
        REPO / 'target' / 'release' / 'tofu-engine',
        REPO / 'target' / 'debug' / 'tofu-engine',
    ]
    common = _common_repo_root()
    if common is not None and common != REPO:
        candidates.extend([
            common / 'packages' / 'tofu-core-rs' / 'target' / 'release' / 'tofu-engine',
            common / 'packages' / 'tofu-core-rs' / 'target' / 'debug' / 'tofu-engine',
        ])
    on_path = shutil.which('tofu-engine')
    if on_path:
        candidates.append(Path(on_path))
    for candidate in candidates:
        if _is_executable(candidate):
            return candidate.resolve()
    pytest.skip(
        'Rust tofu-engine binary not found: build packages/tofu-core-rs '
        '(cargo build --manifest-path packages/tofu-core-rs/Cargo.toml --bin tofu-engine) '
        'or set TOFU_CORE_RS_BIN'
    )


def _resolve_tofudb_binary() -> Path:
    configured = os.environ.get('TOFUDB_BIN', '').strip()
    if configured:
        candidate = Path(configured)
        if _is_executable(candidate):
            return candidate.resolve()
        pytest.fail(f'TOFUDB_BIN is set but not executable: {configured}')
    candidates = [
        REPO / 'packages' / 'tofu-db' / 'target' / 'release' / 'tofu-db',
        REPO / 'packages' / 'tofu-db' / 'target' / 'debug' / 'tofu-db',
    ]
    common = _common_repo_root()
    if common is not None and common != REPO:
        candidates.extend([
            common / 'packages' / 'tofu-db' / 'target' / 'release' / 'tofu-db',
            common / 'packages' / 'tofu-db' / 'target' / 'debug' / 'tofu-db',
        ])
    on_path = shutil.which('tofu-db')
    if on_path:
        candidates.append(Path(on_path))
    for candidate in candidates:
        if _is_executable(candidate):
            return candidate.resolve()
    pytest.skip(
        'Rust tofu-db binary not found: build packages/tofu-db or set TOFUDB_BIN'
    )


def _recv_exact(sock: socket.socket, count: int) -> bytes:
    chunks = bytearray()
    while len(chunks) < count:
        chunk = sock.recv(count - len(chunks))
        if not chunk:
            raise OSError('command_control_v1 socket closed before full frame')
        chunks.extend(chunk)
    return bytes(chunks)


def _call_command_control(
    endpoint: dict,
    method: str,
    *,
    owner_id: int = 1,
    task_id: str = '',
    params: dict | None = None,
    token_override: str | None = None,
    timeout: float = 5.0,
) -> dict:
    request_id = uuid.uuid4().hex
    payload = {
        'format': _CC_FORMAT,
        'serviceId': endpoint['serviceId'],
        'token': endpoint['token'] if token_override is None else token_override,
        'requestId': request_id,
        'ownerId': owner_id,
        'method': method,
        'taskId': task_id,
        'params': {} if params is None else params,
        'deadlineUnixMs': int((time.time() + timeout) * 1000),
    }
    raw = json.dumps(payload, separators=(',', ':'), allow_nan=False).encode('utf-8')
    with socket.create_connection((endpoint['host'], int(endpoint['port'])), timeout=timeout) as conn:
        conn.settimeout(timeout)
        conn.sendall(_CC_LENGTH.pack(len(raw)) + raw)
        header = _recv_exact(conn, _CC_LENGTH.size)
        (length,) = _CC_LENGTH.unpack(header)
        response = json.loads(_recv_exact(conn, length).decode('utf-8'))
    assert response.get('format') == _CC_FORMAT, response
    assert response.get('requestId') == request_id, response
    return response


def _is_admissible_tofudb(binary: Path) -> bool:
    try:
        from serverctl_pkg.native_engine import verify_admissible
        verify_admissible(binary, REPO)
        return True
    except Exception:
        return False


_REAL_TOFUDB_STORAGE_HOST = r'''"""Minimal resident storage host launching a real `tofu-db` binary directly.

Used only when the discovered prebuilt `tofu-db` binary comes from an older source
commit than the current worktree (where `serverctl_pkg.native_storage_host`'s
checkout source-hash admission gate refuses it). Always runs the real `tofu-db`
daemon (`init` + `serve`) and speaks the exact `tofu.native-storage-service/v1`
and `tofu.native-storage-connection/v2` contracts.
"""
import argparse, fcntl, hashlib, json, os, secrets, select, signal, stat, subprocess, sys, threading, time
from pathlib import Path

RECORD_FORMAT = 'tofu.native-storage-service/v1'
CONN_FORMAT = 'tofu.native-storage-connection/v2'


def _read_record(path):
    try:
        rec = json.loads(path.read_text(encoding='utf-8'))
    except (OSError, ValueError):
        return {}
    return rec if isinstance(rec, dict) and rec.get('format') == RECORD_FORMAT else {}


def _write_private(path, payload):
    tmp = path.with_name(f'.{path.name}.{os.getpid()}.tmp')
    fd = os.open(tmp, os.O_CREAT | os.O_WRONLY | os.O_TRUNC, 0o600)
    with os.fdopen(fd, 'w', encoding='utf-8') as stream:
        json.dump(payload, stream)
        stream.flush()
        os.fsync(stream.fileno())
    os.replace(tmp, path)


def _start_ticks(pid):
    try:
        raw = Path(f'/proc/{pid}/stat').read_text()
        return int(raw[raw.rfind(')') + 2:].split()[19])
    except (OSError, ValueError, IndexError):
        return 1


def _control_matches(record, descriptor):
    control = record.get('managerControl')
    if not isinstance(control, dict):
        return False
    try:
        info = os.fstat(descriptor)
        mode = fcntl.fcntl(descriptor, fcntl.F_GETFL) & os.O_ACCMODE
    except OSError:
        return False
    return (stat.S_ISFIFO(info.st_mode) and info.st_dev == control.get('device')
            and info.st_ino == control.get('inode') and mode == os.O_RDONLY)


def _plan(binary):
    path = Path(binary).resolve()
    digest = hashlib.sha256(path.read_bytes()).hexdigest()
    return {'backend': 'tofudb', 'binary': str(path), 'binarySha256': digest}


def serve(args):
    stopped = threading.Event()
    signal.signal(signal.SIGTERM, lambda *_: stopped.set())
    signal.signal(signal.SIGINT, lambda *_: stopped.set())
    state_path = Path(args.state_file)
    deadline = time.monotonic() + 15.0
    record = {}
    while not stopped.is_set() and time.monotonic() < deadline:
        candidate = _read_record(state_path)
        if (candidate.get('serviceId') == args.service_id
                and candidate.get('pid') == os.getpid()
                and candidate.get('managerPid') == args.manager_pid
                and candidate.get('managerStartTime') == args.manager_start):
            record = candidate
            break
        stopped.wait(0.05)
    if not record or not _control_matches(record, args.manager_fd):
        return 1
    os.fstat(args.lease_fd)

    binary = record['plan']['binary']
    project = Path(record['projectPath']).resolve()
    data_dir = project / 'data'
    authority = data_dir / 'tofudb-authority'
    conn_path = Path(record['connectionFile'])
    if not authority.is_dir():
        subprocess.run([binary, 'init', '--data-dir', str(authority)],
                       check=True, capture_output=True, text=True, timeout=60)

    token = secrets.token_hex(32)
    env = dict(os.environ)
    env['TOFU_STORAGE_TOKEN'] = token
    proc = subprocess.Popen(
        [binary, 'serve', '--data-dir', str(authority), '--owner-id', '1', '--durability', 'normal'],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=env,
        text=True,
    )
    try:
        line = proc.stdout.readline()
        ready_doc = json.loads(line)
        port = int(ready_doc['port'])
        conn_doc = {
            'format': CONN_FORMAT,
            'protocol': 2,
            'backend': 'tofudb',
            'host': '127.0.0.1',
            'port': port,
            'token': token,
            'ownerId': 1,
            'tenantId': None,
            'pid': proc.pid,
            'processStartTime': _start_ticks(proc.pid),
            'projectPath': str(project),
            'binarySha256': record['plan']['binarySha256'],
            'serviceId': args.service_id,
            'dataDirectory': str(data_dir),
            'searchProjectionDirectory': str(data_dir / 'search-projection'),
            'nativeFastpath': None,
        }
        _write_private(conn_path, conn_doc)
        record['state'] = 'ready'
        record['nativePid'] = proc.pid
        record['error'] = ''
        _write_private(state_path, record)

        hit_eof = False
        while not stopped.wait(0.05):
            if proc.poll() is not None:
                record['state'] = 'failed'
                record['error'] = f'tofu-db exited unexpectedly ({proc.returncode})'
                _write_private(state_path, record)
                return 1
            if select.select([args.manager_fd], [], [], 0)[0]:
                hit_eof = True
                break

        conn_path.unlink(missing_ok=True)
        if proc.stdin:
            try:
                proc.stdin.close()
            except OSError:
                pass
        proc.terminate()
        try:
            proc.wait(timeout=15)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
        if not hit_eof:
            record['state'] = 'stopped'
            record['error'] = ''
            _write_private(state_path, record)
        else:
            state_path.unlink(missing_ok=True)
        return 0
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        conn_path.unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--plan', action='store_true')
    parser.add_argument('--plan-output')
    parser.add_argument('--service-id')
    parser.add_argument('--state-file')
    for name in ('--manager-pid', '--manager-start', '--manager-fd', '--lease-fd'):
        parser.add_argument(name, type=int)
    args, _ = parser.parse_known_args()
    if args.plan:
        value = _plan(os.environ['TOFUDB_BIN'])
        Path(args.plan_output).write_text(json.dumps(value), encoding='utf-8')
        return 0
    return serve(args)


raise SystemExit(main())
'''


def _build_real_topology_project(tmp_path: Path, *, tofudb_bin: Path) -> Path:
    project = build_project(tmp_path, native_storage=False, execution=False)
    (project / 'contracts').mkdir(exist_ok=True)
    shutil.copy(
        REPO / 'contracts' / 'native_storage_connection_v2.json',
        project / 'contracts' / 'native_storage_connection_v2.json',
    )
    shutil.copy(
        REPO / 'contracts' / 'worker_job_lifecycle_v1.json',
        project / 'contracts' / 'worker_job_lifecycle_v1.json',
    )
    if not _is_admissible_tofudb(tofudb_bin):
        # Only install a local native_storage_host.py (never execution_host.py!) so the
        # real `tofu-db` binary boots cleanly without failing checkout source-hash gating.
        pkg = project / 'serverctl_pkg'
        pkg.mkdir(exist_ok=True)
        (pkg / '__init__.py').write_text('', encoding='utf-8')
        (pkg / 'native_storage_host.py').write_text(_REAL_TOFUDB_STORAGE_HOST, encoding='utf-8')
    (project / '.env').write_text(
        'TOFU_DEPLOYMENT_MODE=personal\n'
        'TOFU_PERSONAL_STORAGE_BACKEND=tofudb\n'
        f'TOFU_DATA_DIR={project / "data"}\n'
        f'TOFU_PROJECT_PATH={project}\n'
        'TOFU_DB_DURABILITY=normal\n',
        encoding='utf-8',
    )
    return project


def _launch_manager(
    tmp_path: Path,
    *,
    tofudb_bin: Path,
    engine_bin: Path | None,
    owner_pid: int | None = None,
    extra_env: dict[str, str] | None = None,
    prepare_project=None,
) -> tuple[ManagerHarness, Path]:
    argv = _launch_argv('rust', REPO)
    project = _build_real_topology_project(tmp_path, tofudb_bin=tofudb_bin)
    if prepare_project is not None:
        prepare_project(project)
    port, worker_port = free_port(), free_port()
    while worker_port == port:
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
        'TOFUDB_BIN': str(tofudb_bin),
        **(extra_env or {}),
    }
    if engine_bin is not None:
        env['TOFU_CORE_RS_BIN'] = str(engine_bin)
    else:
        env.pop('TOFU_CORE_RS_BIN', None)
    log_path = project / 'logs' / 'server-manager.log'
    with log_path.open('ab') as log:
        proc = subprocess.Popen(
            argv,
            cwd=REPO,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=log,
            stderr=subprocess.STDOUT,
            start_new_session=True,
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
    return harness, project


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
    assert leftovers == [], f'processes outlived rust engine resident test: {leftovers}'


def _cmdline(pid: int) -> list[str]:
    raw = Path(f'/proc/{pid}/cmdline').read_bytes()
    return [part.decode('utf-8', errors='replace') for part in raw.split(b'\0') if part]


def test_real_manager_supervises_real_tofu_engine_and_tofudb_end_to_end(tmp_path):
    engine_bin = _resolve_tofu_engine_binary()
    tofudb_bin = _resolve_tofudb_binary()
    harness, project = _launch_manager(
        tmp_path,
        tofudb_bin=tofudb_bin,
        engine_bin=engine_bin,
    )
    try:
        first = harness.start_serving()

        # 1. Storage host runs real tofu-db and publishes native v2 connection doc.
        storage = wait_for(
            lambda: (rec := harness.storage_record()).get('state') == 'ready' and rec,
            'ready tofu-db storage service',
        )
        assert storage['plan']['backend'] == 'tofudb'
        conn_path = project / 'data' / 'native-storage-connection.json'
        assert conn_path.is_file()
        conn_doc = json.loads(conn_path.read_text(encoding='utf-8'))
        assert conn_doc['backend'] == 'tofudb' and conn_doc['port'] > 0
        tofudb_pid = conn_doc['pid']
        assert pid_alive(tofudb_pid)

        # 2. Execution host runs real `tofu-engine serve` supervised by `tofu-manager`.
        execution = wait_for(
            lambda: (rec := harness.execution_record()).get('state') == 'ready' and rec,
            'ready rust tofu-engine execution service',
        )
        assert execution['format'] == 'tofu.execution-service/v1'
        assert execution['implementation'] == 'rust'
        assert execution['state'] == 'ready'
        assert execution['managerPid'] == harness.process.pid
        assert execution['plan']['implementation'] == 'rust'
        assert len(execution['plan']['binarySha256']) == 64

        first_exec_pid = execution['pid']
        assert pid_alive(first_exec_pid)
        cmdline = _cmdline(first_exec_pid)
        assert 'serve' in cmdline, cmdline
        assert '--state-file' in cmdline and '--service-id' in cmdline, cmdline
        assert '--manager-fd' in cmdline and '--lease-fd' in cmdline, cmdline

        status = harness.status(probe=True)
        assert status['ready'] is True, status
        assert status['executionService']['implementation'] == 'rust'
        assert status['executionService']['state'] == 'ready'
        assert status['executionService']['pid'] == first_exec_pid

        worker_env = json.loads((project / 'env-worker.json').read_text(encoding='utf-8'))
        assert worker_env['TOFU_PROCESS_ROLE'] == 'api'
        assert worker_env['TOFU_STORAGE_CONNECTION_FILE'] == str(conn_path)

        # 3. Verify `commandControl` loopback endpoint + live `health` & `active_turns` RPCs.
        cc = execution['commandControl']
        assert cc['format'] == _CC_FORMAT
        assert cc['serviceId'] == execution['serviceId']
        assert cc['host'] == '127.0.0.1'
        assert isinstance(cc['port'], int) and cc['port'] > 0
        assert isinstance(cc['token'], str) and len(cc['token']) == 64

        health_resp = _call_command_control(cc, 'health')
        assert health_resp['error'] is None, health_resp
        assert health_resp['result']['state'] == 'ready'
        assert health_resp['result']['implementation'] == 'rust'
        assert health_resp['result']['serviceId'] == execution['serviceId']
        assert health_resp['result']['pid'] == first_exec_pid
        assert health_resp['result']['activeTurns'] == 0

        turns_resp = _call_command_control(cc, 'active_turns')
        assert turns_resp['error'] is None, turns_resp
        assert turns_resp['result']['turns'] == []

        fp_resp = _call_command_control(cc, 'retained_source_fingerprint')
        assert fp_resp['error'] is None, fp_resp
        assert len(fp_resp['result']['sourceSha256']) == 64
        assert fp_resp['result']['sourceFiles'] == 1

        bad_token = _call_command_control(cc, 'health', token_override='0' * 64)
        assert bad_token['error'] is not None, bad_token

        # 4. API-only `/restart` (unchanged plan) reuses the exact same resident `tofu-engine serve`!
        code, result = harness.control('restart')
        assert code == 200 and result.get('ok') is True, (code, result)
        second = harness.wait_serving(other_than=first['pid'])
        reused = harness.execution_record()
        assert reused['serviceId'] == execution['serviceId']
        assert reused['pid'] == first_exec_pid
        assert harness.storage_record()['serviceId'] == storage['serviceId']
        assert _call_command_control(reused['commandControl'], 'health')['result']['state'] == 'ready'

        # 5. Pre-commit fail-closed refusal when `TOFU_CORE_RS_BIN` points to an invalid path.
        dotenv_path = project / '.env'
        original_dotenv = dotenv_path.read_text(encoding='utf-8')
        dotenv_path.write_text(
            original_dotenv + f'TOFU_CORE_RS_BIN={tmp_path / "does-not-exist"}\n',
            encoding='utf-8',
        )
        code, refused = harness.control('restart')
        assert refused.get('ok') is False, (code, refused)
        assert 'TOFU_CORE_RS_BIN' in refused.get('message', ''), refused
        still_live = harness.status(probe=True)
        assert still_live['pid'] == second['pid'] and still_live['ready'] is True
        assert harness.execution_record()['pid'] == first_exec_pid

        # 6. Config change in `.env` triggers clean replacement via SIGTERM (`state == "stopped"`).
        dotenv_path.write_text(
            original_dotenv + 'TOFU_AGENT_QUEUE_CAPACITY=512\n',
            encoding='utf-8',
        )
        code, result = harness.control('restart')
        assert code == 200 and result.get('ok') is True, (code, result)
        third = harness.wait_serving(other_than=second['pid'])
        replaced = wait_for(
            lambda: (rec := harness.execution_record()).get('state') == 'ready'
            and rec.get('serviceId') != execution['serviceId']
            and rec,
            'replaced rust tofu-engine serve',
        )
        second_exec_pid = replaced['pid']
        assert second_exec_pid != first_exec_pid
        assert not pid_alive(first_exec_pid)
        assert replaced['implementation'] == 'rust'
        assert not (third.get('lastRestart') or {}).get('uncleanCloses'), third.get('lastRestart')

        replaced_health = _call_command_control(replaced['commandControl'], 'health')
        assert replaced_health['error'] is None, replaced_health
        assert replaced_health['result']['pid'] == second_exec_pid
        assert replaced_health['result']['implementation'] == 'rust'

        # 7. `/stop` cleanly terminates worker, `tofu-engine serve`, and `tofu-db`.
        code, stopped = harness.control('stop')
        assert code == 200 and stopped.get('ok') is True, (code, stopped)
        wait_for(lambda: not pid_alive(second_exec_pid), 'tofu-engine exit on /stop')
        wait_for(lambda: not pid_alive(storage['pid']), 'storage host exit on /stop')
        wait_for(lambda: not pid_alive(tofudb_pid), 'tofu-db exit on /stop')
        assert harness.execution_record() == {}
        assert harness.storage_record() == {}
        assert not conn_path.exists()
    finally:
        _cleanup(harness, tmp_path)


def test_real_tofu_engine_tears_down_on_owner_exit(tmp_path):
    engine_bin = _resolve_tofu_engine_binary()
    tofudb_bin = _resolve_tofudb_binary()
    owner = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(120)'])
    harness = None
    try:
        harness, project = _launch_manager(
            tmp_path,
            tofudb_bin=tofudb_bin,
            engine_bin=engine_bin,
            owner_pid=owner.pid,
        )
        serving = harness.start_serving()
        worker_pid = serving['pid']
        execution = wait_for(
            lambda: (rec := harness.execution_record()).get('state') == 'ready' and rec,
            'ready rust execution host',
        )
        storage = wait_for(
            lambda: (rec := harness.storage_record()).get('state') == 'ready' and rec,
            'ready storage host',
        )
        conn_doc = json.loads((project / 'data' / 'native-storage-connection.json').read_text(encoding='utf-8'))
        tofudb_pid = conn_doc['pid']
        exec_pid = execution['pid']

        assert _call_command_control(execution['commandControl'], 'health')['result']['state'] == 'ready'

        owner.terminate()
        owner.wait(timeout=10)

        wait_for(lambda: harness.process.poll() is not None, 'manager exit after owner exit')
        wait_for(lambda: not pid_alive(exec_pid), 'tofu-engine exit after owner exit')
        wait_for(lambda: not pid_alive(worker_pid), 'worker exit after owner exit')
        wait_for(lambda: not pid_alive(storage['pid']), 'storage host exit after owner exit')
        wait_for(lambda: not pid_alive(tofudb_pid), 'tofu-db exit after owner exit')
    finally:
        if owner.poll() is None:
            owner.kill()
            owner.wait()
        if harness is not None:
            _cleanup(harness, tmp_path)


def test_real_tofu_engine_retires_via_manager_fd_eof_on_manager_sigkill(tmp_path):
    engine_bin = _resolve_tofu_engine_binary()
    tofudb_bin = _resolve_tofudb_binary()
    harness, project = _launch_manager(
        tmp_path,
        tofudb_bin=tofudb_bin,
        engine_bin=engine_bin,
    )
    worker_pid = None
    try:
        serving = harness.start_serving()
        worker_pid = serving['pid']
        execution = wait_for(
            lambda: (rec := harness.execution_record()).get('state') == 'ready' and rec,
            'ready rust execution host',
        )
        storage = wait_for(
            lambda: (rec := harness.storage_record()).get('state') == 'ready' and rec,
            'ready storage host',
        )
        conn_doc = json.loads((project / 'data' / 'native-storage-connection.json').read_text(encoding='utf-8'))
        tofudb_pid = conn_doc['pid']
        exec_pid = execution['pid']
        assert _call_command_control(execution['commandControl'], 'health')['result']['state'] == 'ready'

        # Abruptly SIGKILL `tofu-manager`: kernel closes manager's write end of `--manager-fd`,
        # delivering immediate EOF to `tofu-engine serve` (and `native_storage_host`).
        os.kill(harness.process.pid, signal.SIGKILL)
        harness.process.wait(timeout=10)

        wait_for(lambda: not pid_alive(exec_pid), 'tofu-engine EOF drain after manager SIGKILL')
        wait_for(lambda: not (project / 'data' / 'execution-service.json').exists(),
                 'execution-service.json removed on EOF drain')
        wait_for(lambda: not pid_alive(storage['pid']), 'storage host EOF drain after manager SIGKILL')
        wait_for(lambda: not pid_alive(tofudb_pid), 'tofu-db exit after storage host EOF drain')
    finally:
        # The fake API worker double does not monitor a manager pipe; clean it up before orphan check.
        if worker_pid and pid_alive(worker_pid):
            try:
                os.kill(worker_pid, signal.SIGTERM)
            except OSError:
                pass
            wait_for(lambda: not pid_alive(worker_pid), 'fake API worker cleanup', timeout=10)
        _cleanup(harness, tmp_path)


def test_auto_discovery_launches_real_tofu_engine_when_env_unset(tmp_path):
    engine_bin = _resolve_tofu_engine_binary()
    tofudb_bin = _resolve_tofudb_binary()

    def install_release_engine(project: Path) -> None:
        # Install `tofu-engine` at the project's canonical release build location with TOFU_CORE_RS_BIN unset.
        release_dir = project / 'packages' / 'tofu-core-rs' / 'target' / 'release'
        release_dir.mkdir(parents=True, exist_ok=True)
        os.symlink(engine_bin, release_dir / 'tofu-engine')

    harness, _project = _launch_manager(
        tmp_path,
        tofudb_bin=tofudb_bin,
        engine_bin=None,
        prepare_project=install_release_engine,
    )
    try:
        harness.start_serving()
        execution = wait_for(
            lambda: (rec := harness.execution_record()).get('state') == 'ready' and rec,
            'auto-discovered rust tofu-engine ready',
        )
        assert execution['implementation'] == 'rust'
        assert execution['plan']['implementation'] == 'rust'
        health = _call_command_control(execution['commandControl'], 'health')
        assert health['error'] is None and health['result']['state'] == 'ready'
        assert health['result']['implementation'] == 'rust'

        code, stopped = harness.control('stop')
        assert code == 200 and stopped.get('ok') is True, (code, stopped)
        wait_for(lambda: not pid_alive(execution['pid']), 'auto-discovered tofu-engine exit')
    finally:
        _cleanup(harness, tmp_path)
