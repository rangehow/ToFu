"""Manager-owned selected storage runtime; CLI plan and serve entry points."""
from __future__ import annotations

import argparse
import base64
import json
import logging
import os
from pathlib import Path
import select
import signal
import threading

from serverctl_pkg._rust_bridge import call as _rust_call
from serverctl_pkg.native_storage_service import RECORD_FORMAT, RETAINED_ENGINE_ENVIRONMENT, write_record
from serverctl_pkg.restart_budget import NATIVE_DAEMON_STOP_SECONDS

ROOT, _REAL_PATH_READ_BYTES = Path(__file__).resolve().parents[1], Path.read_bytes
_TRANSPORT_KEYS = frozenset({'TOFU_STORAGE_CONNECTION_FILE', 'TOFU_STORAGE_PARENT_PID', 'TOFU_STORAGE_TOKEN',
                             'TOFU_STORAGE_SERVICE_ID', 'TOFU_STORAGE_SERVICE_STATE', RETAINED_ENGINE_ENVIRONMENT})
_AUTHORITY_KEYS = frozenset({'TOFU_PROJECT_PATH', 'TOFU_DATA_DIR', 'TOFU_DATA_LAYOUT', 'TOFU_DEPLOYMENT_MODE',
                             'TOFU_PROCESS_ROLE', 'TOFU_PERSONAL_STORAGE_BACKEND', 'TOFU_POSTGRES_DSN_FILE',
                             'TOFU_REDIS_URL_FILE', 'XDG_DATA_HOME', 'LOCALAPPDATA'})
_PLACEMENT_KEYS = frozenset({'TOFU_LOCAL_DIR', 'XDG_STATE_HOME'})
_LIFECYCLE_FILES = (
    'runtime_guards.py', 'runtime_path_policy.py', 'bootstrap_pkg/process_roles.py', 'bootstrap_pkg/resource_policy_generated.py',
    'serverctl_pkg/native_storage_host.py', 'serverctl_pkg/native_storage_service.py', 'serverctl_pkg/resident_service.py',
    'lib/storage/runtime.py', 'lib/storage/supervisor.py', 'lib/storage/connection_file.py', 'lib/storage/admitted_engine.py',
    'lib/storage/native_launch.py', 'lib/storage/preflight.py', 'contracts/native_storage_connection_v2.json',
    'lib/storage/native_fastpath_auto.py', 'serverctl_pkg/local_placement.py', 'lib/storage/projection_paths.py',
    'lib/storage/startup_budget.py', 'lib/storage/generated_v2_semantics.py',
)
_CONSOLE_FORMAT, _CHILD_STDERR_CONSOLE_LOGGER = '%(asctime)s %(levelname)s %(message)s', 'console.storage_child_stderr'
logger = logging.getLogger('tofu.storage.host')


class _ConsoleFormatter(logging.Formatter):
    def format(self, record):
        return record.getMessage() if record.name == _CHILD_STDERR_CONSOLE_LOGGER else super().format(record)


def _forward_child_stderr_line(raw_line: str) -> None:
    logging.getLogger(_CHILD_STDERR_CONSOLE_LOGGER).info('%s', raw_line[:-1] if raw_line.endswith('\n') else raw_line)


def install_logging():
    from lib.server.server_logging import build_storage_host_logging_runtime
    console = logging.StreamHandler()
    console.setFormatter(_ConsoleFormatter(_CONSOLE_FORMAT))
    qh, listener = build_storage_host_logging_runtime(console_handler=console)
    root = logging.getLogger()
    prev = root.level
    root.setLevel(logging.INFO)
    root.addHandler(qh)
    listener.start()
    def stop():
        root.removeHandler(qh)
        if listener.stop():
            for h in listener.handlers:
                h.close()
        root.setLevel(prev)
    return stop


def prepare_plan(supervisor) -> dict:
    backend, artifact = supervisor._configured_backend(), {}
    if backend == 'tofudb':
        if supervisor._resolve_transport() != 'daemon':
            return {}
        supervisor._resolve_native_daemon_binary()
        binary, digest = supervisor._admitted_native_artifact
        artifact = {'binary': str(binary), 'binarySha256': digest}
    elif backend not in {'sqlite', 'postgres'}:
        raise RuntimeError('Unsupported resident storage authority')
    from lib.storage.projection_paths import resolve_search_projection_paths
    from runtime_guards import _persistent_data_path, without_materialized_resource_defaults
    proj = resolve_search_projection_paths(_persistent_data_path(dict(os.environ)))
    clean_env = dict(without_materialized_resource_defaults(os.environ))
    extra_sources, sql_binary = [], ''
    if backend != 'tofudb':
        from lib.runtime.pinned_import_source import _importable_sources
        from lib.storage.supervisor import _resolve_sql_authority_binary
        extra_sources = list(_importable_sources(str(ROOT / 'lib/storage'), recurse=True, ignore_errors=False))
        sql_binary = str(_resolve_sql_authority_binary() or '')
    payload: dict = {'backend': backend, 'environment': clean_env, 'root': str(ROOT), 'extra_sources': extra_sources, 'sql_binary': sql_binary}
    if Path.read_bytes is not _REAL_PATH_READ_BYTES:
        to_read = [ROOT / r for r in _LIFECYCLE_FILES] + ([] if backend == 'tofudb' else [Path(p) for p in extra_sources] + [
            Path(clean_env[k]) for k in ('TOFU_POSTGRES_DSN_FILE', 'TOFU_REDIS_URL_FILE', 'TOFU_STORAGE_TEST_POSTGRES_DSN_FILE') if clean_env.get(k)])
        payload['file_bytes_b64'] = {str(p): base64.b64encode(p.read_bytes()).decode('ascii') for p in to_read}
    return {'backend': backend, **artifact, 'configurationSha256': _rust_call('serverctl_nsh_plan_identity', payload), 'searchProjectionDirectory': str(proj.directory)}


def _new_supervisor():
    from lib.storage.supervisor import StorageSupervisor
    return StorageSupervisor(connection_file='', child_stderr_forward=_forward_child_stderr_line)


def published_state(status: dict, errors: list[str]) -> tuple[str, bool]:
    st, ret = _rust_call('serverctl_nsh_published_state', {'status': status, 'errors': errors})
    return st, bool(ret)


def _alert_breaker_trip(reason: str) -> None:
    from lib.runtime.runtime_paths import data_root
    from serverctl_pkg.oob_alert import notify_trip
    notify_trip(reason, data_dir=Path(data_root()))


def serve(args, *, supervisor_factory=_new_supervisor) -> int:
    stopped = threading.Event()
    for sig in (signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, lambda *_: stopped.set())
    state_path = Path(args.state_file)
    from serverctl_pkg.resident_service import await_published_record, manager_control_matches
    rec = await_published_record(state_path, service_id=args.service_id, manager_pid=args.manager_pid,
                                 manager_start=args.manager_start, record_format=RECORD_FORMAT, stopped=stopped)
    if not rec:
        return 1
    if not manager_control_matches(rec, args.manager_fd, write=False):
        raise RuntimeError('Native manager control identity does not match its record')
    owner_alive = lambda: not select.select([args.manager_fd], [], [], 0)[0]
    os.fstat(args.lease_fd)
    os.environ['TOFU_STORAGE_SERVICE_ID'] = args.service_id
    os.environ['TOFU_STORAGE_SERVICE_STATE'] = str(state_path)
    os.environ.pop('TOFU_STORAGE_CONNECTION_FILE', None)
    from lib.storage.connection_file import remove_connection_file, write_connection_document
    from lib.storage.runtime import StorageRuntime
    supervisor = supervisor_factory()
    runtime = StorageRuntime(supervisor, on_degraded=_alert_breaker_trip)
    conn, startup_done, errors, token, published = Path(rec['connectionFile']), threading.Event(), [], '', None

    def start():
        try:
            if prepare_plan(supervisor) != rec['plan']:
                raise RuntimeError('native storage configuration changed after preparation')
            if not stopped.is_set() and owner_alive():
                runtime.start_supervised()
        except Exception as exc:
            errors.append(f'{type(exc).__name__}: {str(exc)[:300]}')
            logger.exception('resident native startup failed')
        finally:
            startup_done.set()

    starter = threading.Thread(target=start, name='native-storage-start')
    starter.start()
    try:
        while not stopped.is_set() and owner_alive():
            status = runtime.status()
            state, retrying = published_state(status, errors)
            if status.get('ready') and not errors:
                try:
                    doc = supervisor.connection_document(service_id=args.service_id)
                except RuntimeError:
                    stopped.wait(0.05)
                    continue
                if doc != published:
                    write_connection_document(conn, doc)
                    token, published = doc['token'], doc
                    logger.info('resident storage ready backend=%s pid=%s service=%s', doc['backend'], status.get('pid'), args.service_id)
            elif token:
                remove_connection_file(conn, token=token)
                token, published = '', None
            if rec.get('state') != state or bool(rec.get('retrying')) != retrying:
                rec.update(state=state, retrying=retrying, error=errors[-1] if errors else status.get('last_error', ''), nativePid=status.get('pid'))
                write_record(state_path, rec)
            stopped.wait(0.1)
    except Exception as exc:
        errors.append(f'{type(exc).__name__}: {str(exc)[:300]}')
        logger.exception('resident native host failed')
        raise
    finally:
        normal_stop = stopped.is_set() or not owner_alive()
        stopped.set()
        stop_error = ''
        try:
            if token:
                remove_connection_file(conn, token=token)
            while not startup_done.is_set() and supervisor.status().get('pid') is None:
                startup_done.wait(0.05)
            try:
                runtime.stop(timeout=NATIVE_DAEMON_STOP_SECONDS)
            except Exception as exc:
                stop_error = f'{type(exc).__name__}: {str(exc)[:300]}'
                errors.append(stop_error)
                logger.exception('resident native storage shutdown failed')
            starter.join(timeout=5.0)
            if starter.is_alive():
                stop_error = 'native storage startup did not join shutdown'
                errors.append(stop_error)
            rec.update(state='stopped' if normal_stop and not stop_error else 'failed', error=errors[-1] if errors else '')
            write_record(state_path, rec)
        finally:
            for fd in (args.lease_fd, args.manager_fd):
                try:
                    os.close(fd)
                except OSError:
                    pass
    return 0


def main(*, supervisor_factory=_new_supervisor) -> int:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--plan', action='store_true')
    for flag in ('--plan-output', '--service-id', '--state-file'):
        p.add_argument(flag)
    for flag in ('--manager-pid', '--manager-start', '--manager-fd', '--lease-fd'):
        p.add_argument(flag, type=int)
    args = p.parse_args()
    if args.plan:
        logging.basicConfig(level=logging.INFO, format=_CONSOLE_FORMAT)
        plan = prepare_plan(supervisor_factory())
        if args.plan_output:
            from lib.json_store import write_json_atomic
            write_json_atomic(args.plan_output, plan, mode=0o600)
        else:
            print(json.dumps(plan))
        return 0
    if any(getattr(args, n) is None for n in ('service_id', 'manager_pid', 'manager_start', 'manager_fd', 'lease_fd', 'state_file')):
        p.error('service ownership arguments are required')
    stop_logging = install_logging()
    try:
        return serve(args, supervisor_factory=supervisor_factory)
    finally:
        stop_logging()


if __name__ == '__main__':
    raise SystemExit(main())
