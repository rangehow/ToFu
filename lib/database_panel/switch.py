"""Backend switching and offline SQLite->TofuDB migration orchestration."""

from __future__ import annotations

import os
from pathlib import Path
import re
import subprocess
import sys
import threading
import time
from typing import Any

from lib.error_envelope._rust_bridge import call as _rust_call, register_error_type
from lib.log import get_logger
from lib.runtime.runtime_paths import data_root

logger = get_logger(__name__)
_REPO_ROOT = Path(__file__).resolve().parents[2]
_BACKEND_ENV, _VALID_BACKENDS = 'TOFU_PERSONAL_STORAGE_BACKEND', frozenset({'sqlite', 'tofudb'})
_IMPORT_TIMEOUT_S, _DRAIN_TIMEOUT_S, _PROGRESS_POLL_S = 4 * 60 * 60, 60.0, 0.5
_CHECKPOINT_NAME, _PROGRESS_NAME = 'tofudb-import-checkpoint.json', 'tofudb-import-progress.json'
_SOURCE_COPY_DIR, _SOURCE_COPY_NAME = 'migration', 'tofudb-migration-source.sqlite3'
_AUTHORITY_UUID_RE = re.compile(r'authority_uuid=([0-9a-fA-F-]{36})')
_lock = threading.Lock()
_migration_job: dict[str, Any] | None = None


class _MigrationCancelled(Exception):
    pass


class SwitchError(RuntimeError):
    def __init__(self, code: str, message: str):
        super().__init__(message)
        self.code = code


register_error_type('SwitchError', lambda resp, msg: SwitchError(str(resp.get('code') or 'switch_failed'), msg))


def _call(op: str, **kw: Any) -> Any:
    return _rust_call(op, kw, sanitize=True)


def _env_path() -> Path:
    return _REPO_ROOT / '.env'


def env_file_path() -> Path:
    return _env_path()


def resolve_authority_path(raw: str) -> Path:
    return Path(_call('dbp_switch_resolve_authority_path', raw=raw, data_root=str(data_root()), repo_root=str(_REPO_ROOT)))


def _authority_dir() -> Path:
    return Path(data_root()) / 'tofudb-authority'


def _sqlite_db() -> Path:
    return Path(data_root()) / 'tofu.db'


def _authority_has_data(path: Path) -> bool:
    from lib.database_panel.probe import tofudb_authority_has_data
    return tofudb_authority_has_data(path)


def _is_empty_initialized_authority(path: Path) -> bool:
    return bool(_call('dbp_switch_is_empty_authority', path=str(path), has_data=_authority_has_data(path)))


def describe(engine: dict[str, Any] | None = None, *, full: bool = False) -> dict[str, Any]:
    from lib.database_panel.probe import engine_status
    return _call(
        'dbp_switch_describe', engine=engine_status() if engine is None else engine,
        data_root=str(data_root()), full=full, tofudb_has_data=_authority_has_data(_authority_dir()) if full else None,
    )


def _write_backend_env(backend: str) -> None:
    from tofu_dotenv import update_dotenv_file
    env_file = _env_path()
    if env_file.exists() and not os.access(env_file, os.W_OK):
        raise SwitchError('env_unwritable', f'.env is not writable: {env_file}')
    update_dotenv_file(env_file, {_BACKEND_ENV: backend})
    os.environ[_BACKEND_ENV] = backend
    logger.info('[DatabasePanel] wrote %s=%s to %s', _BACKEND_ENV, backend, env_file)


def _job_snapshot() -> dict[str, Any] | None:
    with _lock:
        if _migration_job is None:
            return None
        raw = {k: v for k, v in _migration_job.items() if k != 'process'}
    return _call('dbp_switch_job_snapshot', job=raw)


def migration_status() -> dict[str, Any]:
    return {'job': _job_snapshot() or _resumable_job()}


def _apply_transition(job: dict[str, Any], event: str, **extra: Any) -> None:
    res = _call('dbp_switch_job_transition', event=event, now=time.time(), **extra)
    with _lock:
        job.update(res['job_patch'])
        job.setdefault('progress', {}).update(res['progress_patch'])


def _terminate_process(process: Any, timeout: float = 10.0) -> None:
    if process is not None and process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            process.kill()


def _finish_completed_cancel(job: dict[str, Any]) -> None:
    _end_migration_gate()
    with _lock:
        switched = bool(job.get('switched'))
    _cleanup_migration_artifacts(switched=switched)
    _apply_transition(job, 'cancelled', set_cancel_requested=True)


def cancel_migration() -> dict[str, Any]:
    with _lock:
        job, job_state = _migration_job, (_migration_job.get('state') if _migration_job is not None else None)
    plan = _call('dbp_switch_plan_cancel', has_job=job is not None, job_state=job_state, data_root=str(data_root()))
    action = plan['action']
    if action == 'discard':
        _end_migration_gate()
        _cleanup_migration_artifacts(switched=False)
        return plan['response']
    if action == 'noop':
        return plan['response']
    assert job is not None
    with _lock:
        job['cancelRequested'], job['state'] = True, 'cancelling'
        process = job.get('process')
    _terminate_process(process, timeout=10.0)
    if action == 'cancel_completed':
        threading.Thread(target=_finish_completed_cancel, args=(job,), name='database-panel-cancel', daemon=True).start()
    else:
        _end_migration_gate()
    return plan['response']


def _set_progress(job: dict[str, Any], **fields: Any) -> None:
    res = _call('dbp_switch_apply_progress', now=time.time(), **fields)
    with _lock:
        if res.get('job_phase') is not None:
            job['phase'] = res['job_phase']
        job.setdefault('progress', {}).update(res['progress_patch'])


def _set_phase(job: dict[str, Any], phase: str) -> None:
    _set_progress(job, phase=phase)


def _cancelled(job: dict[str, Any]) -> bool:
    with _lock:
        return bool(job.get('cancelRequested'))


def _check_cancel(job: dict[str, Any]) -> None:
    if _cancelled(job):
        raise _MigrationCancelled()


def _storage_client():
    from lib.storage.service import get_storage_client
    return get_storage_client(write=True)


def _end_migration_gate() -> None:
    try:
        _storage_client().maintenance('system.end_migration', deadline=30.0)
    except Exception:  # noqa: BLE001 - best-effort release after a failed job
        logger.warning('[DatabasePanel] could not release the migration gate', exc_info=True)


def _cleanup_migration_artifacts(*, switched: bool) -> None:
    if switched:
        try:
            _write_backend_env('sqlite')
        except Exception:  # noqa: BLE001 - the source still holds the data
            logger.warning('[DatabasePanel] could not revert backend selection', exc_info=True)
    _call('dbp_switch_cleanup_artifacts', data_root=str(data_root()))


def _read_import_progress() -> dict[str, Any] | None:
    return _call('dbp_switch_read_import_progress', path=str(Path(data_root()) / _PROGRESS_NAME))


def _update_import_progress(job: dict[str, Any]) -> None:
    value = _read_import_progress()
    if value:
        formatted = _call('dbp_switch_format_import_progress', value=value)
        if formatted:
            _set_progress(job, **formatted)


def _uuid_from_checkpoint(checkpoint: Path) -> str:
    return _call('dbp_switch_uuid_from_checkpoint', checkpoint_path=str(checkpoint))


def _migration_source_copy() -> Path:
    return Path(data_root()) / _SOURCE_COPY_DIR / _SOURCE_COPY_NAME


def _remove_migration_source() -> None:
    _call('dbp_switch_remove_migration_source', data_root=str(data_root()))


def _copy_snapshot(source: Path, destination: Path) -> None:
    _call('dbp_switch_copy_snapshot', source=str(source), destination=str(destination))


def _settle_migration_source(source: Path) -> None:
    from lib.storage.tofudb_migration.source_settlement import SettlementRefused, settle_source
    try:
        settlement = settle_source(source.resolve(), execute=True)
    except SettlementRefused as exc:
        _remove_migration_source()
        raise SwitchError('settle_failed', str(exc)) from exc
    except Exception:
        _remove_migration_source()
        raise
    _call('dbp_switch_validate_settlement', settlement=settlement, data_root=str(data_root()))


def _prepare_migration_source(backup: Path) -> Path:
    copy = _migration_source_copy()
    _copy_snapshot(backup, copy)
    _settle_migration_source(copy)
    return copy


def _resumable_job() -> dict[str, Any] | None:
    job = _call('dbp_switch_resumable_job', data_root=str(data_root()))
    if job is not None:
        _update_import_progress(job)
    return job


def _abort_migration(job: dict[str, Any], process: Any, *, failed_exc: Exception | None = None) -> None:
    cancelled = failed_exc is None or getattr(failed_exc, 'code', '') == 'database_cancelled' or _cancelled(job)
    if cancelled:
        if process is not None and process.poll() is None:
            process.terminate()
    else:
        assert failed_exc is not None
        logger.warning('[DatabasePanel] migration failed: %s: %s', type(failed_exc).__name__, str(failed_exc)[:400])
        _terminate_process(process, timeout=5.0)
    _end_migration_gate()
    with _lock:
        owns_target, switched = bool(job.get('ownsTarget')), bool(job.get('switched'))
    if owns_target:
        _cleanup_migration_artifacts(switched=switched)
    if cancelled:
        _apply_transition(job, 'cancelled')
    else:
        assert failed_exc is not None
        _apply_transition(job, 'failed', error_code=str(getattr(failed_exc, 'code', type(failed_exc).__name__)), error_message=str(failed_exc))


def _run_migration(job: dict[str, Any], binary: str) -> None:
    root = str(data_root())
    authority, checkpoint, process = _authority_dir(), Path(root) / _CHECKPOINT_NAME, None
    try:
        from lib.storage.generated_tofudb_migration import OPERATOR_SESSION
        from lib.storage.supervisor import _tofudb_scope_ids
        from runtime_guards import storage_backup_timeout_seconds

        init_plan = _call('dbp_switch_migration_init_plan', data_root=root)
        if init_plan['stale_cleaned']:
            logger.warning('[DatabasePanel] discarding a stale migration journal without its bound snapshot')
        _set_progress(job, phase='pause', percent=5 if init_plan['resuming'] else 1, message='Freezing writes to resume the pinned snapshot' if init_plan['resuming'] else 'Pausing database writes')
        client = _storage_client()
        client.maintenance('system.begin_migration', deadline=_DRAIN_TIMEOUT_S)
        with _lock:
            job['writesPaused'] = True
        _check_cancel(job)
        if init_plan['resuming']:
            source, authority_uuid = init_plan['source'], _uuid_from_checkpoint(checkpoint)
            with _lock:
                job['ownsTarget'] = True
            _set_progress(job, phase='import', percent=15, message='Resuming the interrupted migration')
        else:
            _set_progress(job, phase='snapshot', percent=8, message='Creating a verified snapshot; writes are paused')
            validated = _call('dbp_switch_validate_backup_summary', summary=client.maintenance('system.backup', deadline=float(storage_backup_timeout_seconds())))
            job['snapshotBytes'] = validated['bytes']
            _check_cancel(job)
            _set_progress(job, phase='settle', percent=11, message='Settling running turns in the migration snapshot')
            source = str(_prepare_migration_source(Path(resolve_authority_path(validated['backup_raw']))))
            _check_cancel(job)
            _set_progress(job, phase='init', percent=12, message='Initializing the TofuDB authority')
            authority_uuid = _call('dbp_switch_init_authority', data_root=root, has_data=_authority_has_data(authority), binary=binary, timeout_s=300.0)
            with _lock:
                job['ownsTarget'] = True
        _set_progress(job, phase='import', percent=15, message='Importing SQLite data into TofuDB')
        owner_id, tenant_id = _tofudb_scope_ids()
        cmd = _call(
            'dbp_switch_build_import_command', python_exe=sys.executable, source=source, data_root=root, binary=binary,
            owner_id=owner_id, tenant_id=tenant_id, batch_rows=OPERATOR_SESSION['maximumCatalogPageRows'],
            authority_uuid=authority_uuid, base_env=dict(os.environ),
        )
        with Path(cmd['log_path']).open('w', encoding='utf-8') as log:
            process = subprocess.Popen(cmd['command'], cwd=str(_REPO_ROOT), stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT, env=cmd['env'])
            with _lock:
                job['process'] = process
            while process.poll() is None:
                _update_import_progress(job)
                if _cancelled(job):
                    _terminate_process(process, timeout=10.0)
                    raise _MigrationCancelled()
                time.sleep(_PROGRESS_POLL_S)
        with _lock:
            job['process'] = None
        _update_import_progress(job)
        ev = _call('dbp_switch_eval_import_exit', returncode=process.returncode, data_root=root)
        if not ev['ok']:
            with _lock:
                job['resumeSupported'] = bool(ev['resume_supported'])
            raise SwitchError(ev['code'], ev['message'])
        _check_cancel(job)
        _set_progress(job, phase='verify', percent=92, message='Verifying the imported TofuDB authority')
        _call('dbp_switch_verify_authority', data_root=root, binary=binary, timeout_s=float(_IMPORT_TIMEOUT_S))
        _check_cancel(job)
        _set_progress(job, phase='switch', percent=99, message='Activating TofuDB on restart')
        _write_backend_env('tofudb')
        _call('dbp_switch_retire_migration_artifacts', data_root=root)
        _apply_transition(job, 'done')
        logger.info('[DatabasePanel] sqlite->tofudb migration complete')
    except _MigrationCancelled:
        _abort_migration(job, process)
    except Exception as exc:  # noqa: BLE001 - job failure must surface
        _abort_migration(job, process, failed_exc=exc)


def request_switch(target: str, *, migrate: bool = False) -> dict[str, Any]:
    global _migration_job
    from lib.database_panel.probe import EngineUnavailableError, configured_backend, resolve_tofudb_binary

    normalized = _call('dbp_switch_preflight', target=target or '', current=configured_backend(), job=_job_snapshot())
    binary = ''
    if normalized == 'tofudb':
        try:
            binary = resolve_tofudb_binary()
        except EngineUnavailableError as exc:
            raise SwitchError(exc.code, str(exc)) from exc
    plan = _call('dbp_switch_plan_action', target=normalized, migrate=migrate, description=describe(full=True), data_root=str(data_root()), now=time.time())
    if plan['action'] == 'start_migration':
        job = plan['job']
        with _lock:
            _migration_job = job
        threading.Thread(target=_run_migration, args=(job, binary), name='database-panel-migration', daemon=True).start()
        return plan['response']
    _write_backend_env(plan['backend'])
    return plan['response']
