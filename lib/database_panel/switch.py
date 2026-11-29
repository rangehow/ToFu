"""Backend switching for the database panel.

Selection persists as ``TOFU_PERSONAL_STORAGE_BACKEND`` in the project
``.env`` and takes effect through the existing restart machinery — there is
no runtime store switching (docs/STORAGE.md).  Data is never deleted by a
switch: each backend keeps its own authority location, so switching back
restores the previous state.

SQLite→TofuDB with ``migrate=True`` runs the certified offline import
(``lib.storage_authority_sql.migration.tofudb_migration_import``) against a verified online
backup artifact of the live SQLite authority, so the server keeps serving
during migration.  TofuDB→SQLite has no export tool; the TofuDB authority
is retained untouched and the SQLite side starts fresh.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import threading
import time
import uuid
from typing import Any

from lib.log import get_logger
from lib.runtime.runtime_paths import data_root

logger = get_logger(__name__)

_REPO_ROOT = Path(__file__).resolve().parents[2]
_BACKEND_ENV = 'TOFU_PERSONAL_STORAGE_BACKEND'
_VALID_BACKENDS = frozenset({'sqlite', 'tofudb'})
_IMPORT_TIMEOUT_S = 4 * 60 * 60
_CHECKPOINT_NAME = 'tofudb-import-checkpoint.json'
_PROGRESS_NAME = 'tofudb-import-progress.json'
# Stable migration-owned snapshot: the checkpoint binds these exact bytes, so
# resume must reuse this copy instead of taking a new (and therefore binding-
# mismatched) backup of the live authority.
_SOURCE_COPY_DIR = 'migration'
_SOURCE_COPY_NAME = 'tofudb-migration-source.sqlite3'
_AUTHORITY_UUID_RE = re.compile(r'authority_uuid=([0-9a-fA-F-]{36})')
# A writer drain only needs to cover the transaction watchdog window; the
# import itself is not bounded by this value.
_DRAIN_TIMEOUT_S = 60.0
_PROGRESS_POLL_S = 0.5

_lock = threading.Lock()
_migration_job: dict[str, Any] | None = None


class _MigrationCancelled(Exception):
    """The operator abandoned the migration; cleanup owns the outcome."""


class SwitchError(RuntimeError):
    """Typed validation failure; ``code`` is stable for the UI."""

    def __init__(self, code: str, message: str):
        super().__init__(message)
        self.code = code


def _env_path() -> Path:
    return _REPO_ROOT / '.env'


def env_file_path() -> Path:
    """Public accessor for the project .env (routes write through it too)."""
    return _env_path()


def resolve_authority_path(raw: str) -> Path:
    """Resolve one authority-returned path (absolute, or project-relative).

    The backup operation returns paths relative to the sidecar's project
    root; in personal mode that root may be the data directory or the
    checkout, so resolve by existence against both.
    """
    path = Path(raw)
    if path.is_absolute():
        return path
    for base in (Path(data_root()), _REPO_ROOT):
        candidate = base / path
        if candidate.exists():
            return candidate.resolve()
    return (Path(data_root()) / path).resolve()


def _authority_dir() -> Path:
    return Path(data_root()) / 'tofudb-authority'


def _sqlite_db() -> Path:
    return Path(data_root()) / 'tofu.db'


def _authority_has_data(path: Path) -> bool:
    from lib.database_panel.probe import tofudb_authority_has_data

    return tofudb_authority_has_data(path)


def _is_empty_initialized_authority(path: Path) -> bool:
    """An init-only authority (no content blocks) — safe to re-init.

    A crash between ``tofu-db init`` and the import leaves exactly this
    shape; replacing it loses nothing because there is no user content.
    Anything unreadable or unexpected answers False (never destructive).
    """
    try:
        if not path.is_dir() or _authority_has_data(path):
            return False
        total = 0
        for root, _dirs, files in os.walk(path):
            for name in files:
                total += (Path(root) / name).stat().st_size
                if total > 256 * 1024:
                    return False
        return True
    except OSError:
        return False


def describe(engine: dict[str, Any] | None = None, *, full: bool = False
             ) -> dict[str, Any]:
    """Share display evidence; only mutation asks for a full data witness."""
    from lib.database_panel.probe import engine_status

    engine = engine_status() if engine is None else engine

    sqlite_db = _sqlite_db()
    sqlite_bytes = 0
    try:
        if sqlite_db.is_file():
            sqlite_bytes = sqlite_db.stat().st_size
    except OSError:
        sqlite_bytes = 0
    return {
        'current': engine['backend'],
        'sqlite': {
            **engine['engines']['sqlite'],
            'hasData': sqlite_bytes > 0 if full else engine['engines']['sqlite']['hasData'],
            'dataBytes': sqlite_bytes,
        },
        'tofudb': {
            **engine['engines']['tofudb'],
            'hasData': (_authority_has_data(_authority_dir()) if full
                        else engine['engines']['tofudb']['hasData']),
            'authorityPath': str(_authority_dir()),
        },
    }


def _write_backend_env(backend: str) -> None:
    from tofu_dotenv import update_dotenv_file

    env_file = _env_path()
    if env_file.exists() and not os.access(env_file, os.W_OK):
        raise SwitchError('env_unwritable', f'.env is not writable: {env_file}')
    update_dotenv_file(env_file, {_BACKEND_ENV: backend})
    # The approval-gated restart re-execs THIS process, so the child inherits
    # this environment; boot-time dotenv loading never overrides an existing
    # variable (tofu_dotenv.load_dotenv_file). Publishing the new selection
    # here is what lets the re-exec actually land on the chosen backend.
    # Nothing re-reads the selection in the running process except a
    # crash-restart of the same supervisor — which would then simply apply
    # the user's requested switch a little earlier, with both stores intact.
    os.environ[_BACKEND_ENV] = backend
    logger.info('[DatabasePanel] wrote %s=%s to %s',
                _BACKEND_ENV, backend, env_file)


def _job_snapshot() -> dict[str, Any] | None:
    with _lock:
        if _migration_job is None:
            return None
        snapshot = {key: _migration_job.get(key, False) for key in (
            'id', 'state', 'phase', 'startedAt', 'finishedAt', 'error',
            'resumeSupported', 'cancelRequested', 'writesPaused',
            'restartRequired')}
        snapshot['progress'] = dict(_migration_job.get('progress') or {})
        return snapshot


def migration_status() -> dict[str, Any]:
    job = _job_snapshot()
    if job is None:
        # The in-memory job dies with the server; the checkpoint and its
        # bound snapshot survive, so the panel can offer an explicit resume
        # or discard instead of pretending no migration happened.
        job = _resumable_job()
    return {'job': job}


def _finish_completed_cancel(job: dict[str, Any]) -> None:
    _end_migration_gate()
    with _lock:
        switched = bool(job.get('switched'))
    _cleanup_migration_artifacts(switched=switched)
    with _lock:
        job['state'] = 'cancelled'
        job['error'] = ''
        job['writesPaused'] = False
        job['restartRequired'] = False
        job['cancelRequested'] = True
        job['finishedAt'] = time.time()
    _set_progress(job, phase='cancelled', percent=0,
                  message='Migration abandoned; SQLite writes resumed.')


def cancel_migration() -> dict[str, Any]:
    """Abandon the current migration and restore writable SQLite service."""
    with _lock:
        job = _migration_job
    if job is None:
        # After a restart the in-memory job is gone but the journal and its
        # bound snapshot remain; discarding them is the only safe exit and
        # never touches the live SQLite authority.
        checkpoint = Path(data_root()) / _CHECKPOINT_NAME
        if not checkpoint.is_file():
            raise SwitchError('no_migration', 'no database migration is available')
        _end_migration_gate()
        _cleanup_migration_artifacts(switched=False)
        return {'cancelled': True, 'state': 'discarded'}
    with _lock:
        if job.get('state') in ('cancelled', 'failed'):
            return {'cancelled': False, 'state': job.get('state')}
        job['cancelRequested'] = True
        completed = job.get('state') == 'done'
        if not completed:
            job['state'] = 'cancelling'
        process = job.get('process')
    if process is not None and process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            process.kill()
    if completed:
        with _lock:
            job['state'] = 'cancelling'
        threading.Thread(
            target=_finish_completed_cancel, args=(job,),
            name='database-panel-cancel', daemon=True).start()
    else:
        # This aborts a snapshot immediately; the migration thread observes
        # the cancel flag and owns artifact cleanup.
        _end_migration_gate()
    return {'cancelled': True, 'state': job.get('state')}


def _set_progress(
    job: dict[str, Any], *, phase: str | None = None,
    percent: float | None = None, message: str | None = None,
    domain: str | None = None, rows: int | None = None,
    total: int | None = None,
) -> None:
    with _lock:
        if phase is not None:
            job['phase'] = phase
        progress = job.setdefault('progress', {})
        if phase is not None:
            progress['phase'] = phase
        if percent is not None:
            progress['percent'] = max(0.0, min(100.0, float(percent)))
        if message is not None:
            progress['message'] = message
        if domain is not None:
            progress['domain'] = domain
        if rows is not None:
            progress['rows'] = int(rows)
        if total is not None:
            progress['total'] = int(total)
        progress['updatedAt'] = time.time()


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
        _storage_client().maintenance(
            'system.end_migration', deadline=30.0)
    except Exception:  # noqa: BLE001 - best-effort release after a failed job
        logger.warning('[DatabasePanel] could not release the migration gate',
                       exc_info=True)


def _cleanup_migration_artifacts(*, switched: bool) -> None:
    """Remove only artifacts this panel owns; the SQLite source is untouched."""
    if switched:
        try:
            _write_backend_env('sqlite')
        except Exception:  # noqa: BLE001 - the source still holds the data
            logger.warning('[DatabasePanel] could not revert backend selection',
                           exc_info=True)
    authority = _authority_dir()
    try:
        if authority.is_dir():
            shutil.rmtree(authority, ignore_errors=True)
    except OSError:
        logger.warning('[DatabasePanel] abandoned authority cleanup failed',
                       exc_info=True)
    try:
        (Path(data_root()) / _CHECKPOINT_NAME).unlink(missing_ok=True)
        (Path(data_root()) / _PROGRESS_NAME).unlink(missing_ok=True)
        _remove_migration_source()
    except OSError:
        logger.warning('[DatabasePanel] abandoned checkpoint cleanup failed',
                       exc_info=True)


def _read_import_progress() -> dict[str, Any] | None:
    path = Path(data_root()) / _PROGRESS_NAME
    try:
        value = json.loads(path.read_text(encoding='utf-8'))
    except (OSError, ValueError):
        return None
    return value if isinstance(value, dict) else None


def _update_import_progress(job: dict[str, Any]) -> None:
    value = _read_import_progress()
    if not value:
        return
    try:
        index = max(0, int(value.get('index') or 0))
        domains = max(1, int(value.get('domains') or 1))
        rows = max(0, int(value.get('rows') or 0))
        total = max(0, int(value.get('total') or 0))
    except (TypeError, ValueError):
        return
    fraction = min(1.0, rows / total) if total else 0.0
    if value.get('complete'):
        fraction = 1.0
    percent = 15.0 + 75.0 * ((index + fraction) / domains)
    domain = str(value.get('domain') or '')
    message = f'Importing {domain}'
    if total:
        message += f' ({rows:,}/{total:,} rows)'
    elif rows:
        message += f' ({rows:,} rows)'
    _set_progress(job, phase='import', percent=percent, message=message,
                  domain=domain, rows=rows, total=total)


def _uuid_from_checkpoint(checkpoint: Path) -> str:
    """Recover the bound target authority UUID from a resume journal."""
    import json as _json

    try:
        raw = _json.loads(checkpoint.read_text(encoding='utf-8'))
    except (OSError, ValueError) as exc:
        raise SwitchError(
            'resume_unsupported',
            f'migration checkpoint is unreadable: {type(exc).__name__}') from exc

    def _walk(node: Any) -> str:
        if isinstance(node, dict):
            for key, value in node.items():
                if key == 'target_authority_uuid' and isinstance(value, str):
                    return value
                found = _walk(value)
                if found:
                    return found
        elif isinstance(node, list):
            for item in node:
                found = _walk(item)
                if found:
                    return found
        return ''

    uuid = _walk(raw)
    if not uuid:
        raise SwitchError(
            'resume_unsupported',
            'migration checkpoint carries no target authority identity')
    return uuid


def _migration_source_copy() -> Path:
    return Path(data_root()) / _SOURCE_COPY_DIR / _SOURCE_COPY_NAME


def _remove_migration_source() -> None:
    copy = _migration_source_copy()
    for suffix in ('', '-wal', '-shm'):
        Path(str(copy) + suffix).unlink(missing_ok=True)
    try:
        copy.parent.rmdir()
    except OSError:
        pass


def _copy_snapshot(source: Path, destination: Path) -> None:
    """Copy the verified backup into the migration-owned stable snapshot."""
    destination.parent.mkdir(parents=True, exist_ok=True)
    for suffix in ('', '-wal', '-shm'):
        part = Path(str(source) + suffix)
        if not part.is_file():
            continue
        target = Path(str(destination) + suffix)
        target.unlink(missing_ok=True)
        copied = None
        try:
            copied = subprocess.run(
                ['cp', '--reflink=auto', '--', str(part), str(target)],
                capture_output=True, text=True, timeout=_IMPORT_TIMEOUT_S)
        except (OSError, subprocess.SubprocessError):
            copied = None
        if copied is None or copied.returncode != 0:
            shutil.copyfile(part, target)


def _settle_migration_source(source: Path) -> None:
    """Settle running turns in the migration-owned snapshot, never the live DB."""
    from lib.storage_authority_sql.migration.source_settlement import (
        SettlementRefused, settle_source,
    )

    try:
        settlement = settle_source(source.resolve(), execute=True)
    except SettlementRefused as exc:
        _remove_migration_source()
        raise SwitchError('settle_failed', str(exc)) from exc
    except Exception:
        _remove_migration_source()
        raise
    after = settlement.get('after') or {}
    remaining = sum(int(after.get(name) or 0) for name in (
        'runningAttempts', 'runningConversationAttempts', 'runningTurns',
        'projectionCheckpoints'))
    if settlement.get('ok') is not True or remaining:
        _remove_migration_source()
        raise SwitchError(
            'settle_failed',
            'the migration snapshot still holds running turns; retry after they finish')


def _prepare_migration_source(backup: Path) -> Path:
    """Copy the verified backup and settle the copy for the importer."""
    copy = _migration_source_copy()
    _copy_snapshot(backup, copy)
    _settle_migration_source(copy)
    return copy


def _resumable_job() -> dict[str, Any] | None:
    """Report an interrupted migration whose bound snapshot still exists."""
    checkpoint = Path(data_root()) / _CHECKPOINT_NAME
    copy = _migration_source_copy()
    if not (checkpoint.is_file() and copy.is_file() and _authority_dir().is_dir()):
        return None
    job: dict[str, Any] = {
        'id': 'resumable',
        'state': 'resumable',
        'phase': 'import',
        'startedAt': 0.0,
        'finishedAt': 0.0,
        'error': '',
        'resumeSupported': True,
        'cancelRequested': False,
        'writesPaused': False,
        'restartRequired': False,
        'progress': {
            'phase': 'import', 'percent': 15,
            'message': 'Resume the interrupted migration',
            'domain': '', 'rows': 0, 'total': 0,
        },
    }
    _update_import_progress(job)
    return job


def _run_migration(job: dict[str, Any], binary: str) -> None:
    """Pause writes, snapshot, import, verify, then await the restart.

    Writes stay paused from the first snapshot byte until the service is
    restarted on TofuDB or the operator abandons the job. That is what makes
    the migrated snapshot exact instead of a losing race with live writers.
    """
    global _migration_job
    authority = _authority_dir()
    checkpoint = Path(data_root()) / _CHECKPOINT_NAME
    progress_path = Path(data_root()) / _PROGRESS_NAME
    log_path = Path(data_root()) / 'tofudb-import.log'
    client = None
    process = None
    try:
        from runtime_guards import storage_backup_timeout_seconds

        def _init_authority() -> str:
            init = subprocess.run(
                [binary, 'init', '--data-dir', str(authority)],
                capture_output=True, text=True, timeout=300)
            if init.returncode != 0:
                raise SwitchError(
                    'init_failed',
                    f'tofu-db init failed: {(init.stderr or init.stdout)[:300]}')
            match = _AUTHORITY_UUID_RE.search(init.stdout or '')
            if not match:
                raise SwitchError(
                    'init_failed', 'tofu-db init reported no authority_uuid')
            return match.group(1)

        source_copy = _migration_source_copy()
        resuming = (checkpoint.is_file() and source_copy.is_file()
                    and authority.is_dir())
        if resuming:
            # The journal binds this exact snapshot; resume it instead of
            # taking a new backup (which could never match the binding).
            # Freeze writes now: the operator was told that writes made
            # after the interruption are not part of this snapshot.
            _set_progress(job, phase='pause', percent=5,
                          message='Freezing writes to resume the pinned snapshot')
            client = _storage_client()
            client.maintenance(
                'system.begin_migration', deadline=_DRAIN_TIMEOUT_S)
            with _lock:
                job['writesPaused'] = True
            _check_cancel(job)
            source = str(source_copy)
            authority_uuid = _uuid_from_checkpoint(checkpoint)
            with _lock:
                job['ownsTarget'] = True
            _set_progress(job, phase='import', percent=15,
                          message='Resuming the interrupted migration')
        else:
            if checkpoint.is_file():
                # A journal whose bound snapshot is gone can never resume: the
                # live authority moved on. Discard the migration-owned partial
                # target and start a fresh, exact migration.
                logger.warning(
                    '[DatabasePanel] discarding a stale migration journal '
                    'without its bound snapshot')
                checkpoint.unlink(missing_ok=True)
                _remove_migration_source()
                if authority.is_dir():
                    shutil.rmtree(authority, ignore_errors=True)
            _set_progress(job, phase='pause', percent=1,
                          message='Pausing database writes')
            client = _storage_client()
            client.maintenance(
                'system.begin_migration', deadline=_DRAIN_TIMEOUT_S)
            with _lock:
                job['writesPaused'] = True
            _check_cancel(job)
            _set_progress(job, phase='snapshot', percent=8,
                          message='Creating a verified snapshot; writes are paused')
            summary = client.maintenance(
                'system.backup',
                deadline=float(storage_backup_timeout_seconds()))
            if (not isinstance(summary, dict) or summary.get('ok') is not True
                    or not summary.get('backup')):
                raise SwitchError('snapshot_failed', 'verified backup returned an invalid result')
            backup = Path(resolve_authority_path(str(summary['backup'])))
            job['snapshotBytes'] = int(summary.get('bytes') or 0)
            _check_cancel(job)
            _set_progress(job, phase='settle', percent=11,
                          message='Settling running turns in the migration snapshot')
            # The verified backup stays pristine as the rollback anchor; the
            # importer targets a settled, migration-owned copy of those bytes.
            source_copy = _prepare_migration_source(backup)
            source = str(source_copy)
            _check_cancel(job)

            authority_present = authority.is_dir() and any(authority.iterdir())
            if not authority_present:
                _set_progress(job, phase='init', percent=12,
                              message='Initializing the TofuDB authority')
                authority_uuid = _init_authority()
            elif _is_empty_initialized_authority(authority):
                # Crash window between init and import: no user content exists,
                # so re-initializing loses nothing.
                _set_progress(job, phase='init', percent=12,
                              message='Initializing the TofuDB authority')
                shutil.rmtree(authority)
                authority_uuid = _init_authority()
            else:
                raise SwitchError(
                    'authority_not_empty',
                    'a TofuDB authority with user content already exists')
            with _lock:
                job['ownsTarget'] = True
        _set_progress(job, phase='import', percent=15,
                      message='Importing SQLite data into TofuDB')
        from lib.storage.supervisor import _tofudb_scope_ids

        owner_id, tenant_id = _tofudb_scope_ids()
        from lib.storage_authority_sql.migration.generated_tofudb_migration import (
            OPERATOR_SESSION,
        )

        command = [
            sys.executable, '-m',
            'lib.storage_authority_sql.migration.tofudb_migration_import',
            '--source', source,
            '--checkpoint', str(checkpoint),
            '--binary', binary,
            '--target', str(authority),
            '--owner-id', str(owner_id),
            '--tenant-id', str(tenant_id or 1),
            '--batch-rows', str(OPERATOR_SESSION['maximumCatalogPageRows']),
        ]
        if authority_uuid:
            command += ['--authority-uuid', authority_uuid]
        progress_path.unlink(missing_ok=True)
        command += ['--progress-file', str(progress_path)]
        # The documented cutover bulk lane: write-time re-reads are redundant
        # with completion/resume verification. Domains with a batch verifier
        # (events, receipts) still authenticate every committed run before any
        # checkpoint advances.
        environment = dict(os.environ)
        # The runbook's documented cutover bulk lane: bound transfer buffers
        # (not correctness) so large documents do not fragment the payload
        # catalog; per-command deadlines and user cancellation remain the
        # liveness controls. A fixed wall-clock import cap would refuse large
        # legitimate stores by data size alone.
        environment.setdefault('TOFU_MIGRATION_SKIP_ROW_VERIFY', '1')
        environment.setdefault('TOFU_DB_PAYLOAD_SEGMENT_CACHE_BYTES', '4294967296')
        environment.setdefault('TOFU_DB_CHECKPOINT_MATERIALIZE_BATCH_BYTES', '67108864')
        with log_path.open('w', encoding='utf-8') as log:
            process = subprocess.Popen(
                command, cwd=str(_REPO_ROOT), stdin=subprocess.DEVNULL,
                stdout=log, stderr=subprocess.STDOUT, env=environment)
            with _lock:
                job['process'] = process
            while process.poll() is None:
                _update_import_progress(job)
                if _cancelled(job):
                    process.terminate()
                    try:
                        process.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        process.kill()
                    raise _MigrationCancelled()
                time.sleep(_PROGRESS_POLL_S)
        with _lock:
            job['process'] = None
        _update_import_progress(job)
        if process.returncode != 0:
            with _lock:
                job['resumeSupported'] = checkpoint.is_file()
            tail = ''
            try:
                tail = log_path.read_text(encoding='utf-8', errors='replace')[-600:]
            except OSError:
                pass
            raise SwitchError(
                'import_failed',
                f'migration import exited {process.returncode}: {tail}')
        _check_cancel(job)
        _set_progress(job, phase='verify', percent=92,
                      message='Verifying the imported TofuDB authority')
        verify = subprocess.run(
            [binary, 'verify', '--data-dir', str(authority)],
            capture_output=True, text=True, timeout=_IMPORT_TIMEOUT_S)
        verdict = (verify.stdout or '') + (verify.stderr or '')
        if verify.returncode != 0 or 'verdict=ok' not in verdict \
                or 'missing_blocks=0' not in verdict:
            raise SwitchError(
                'verify_failed',
                f'native verification refused the import: {verdict[-400:]}')
        _check_cancel(job)
        _set_progress(job, phase='switch', percent=99,
                      message='Activating TofuDB on restart')
        _write_backend_env('tofudb')
        # The verified target is complete: retire the resume journal and its
        # 30 GB bound snapshot so a later status read cannot mistake a
        # finished migration for an interrupted one. The authority and the
        # SQLite rollback anchor stay untouched.
        checkpoint.unlink(missing_ok=True)
        progress_path.unlink(missing_ok=True)
        _remove_migration_source()
        with _lock:
            job['switched'] = True
            job['state'] = 'done'
            job['restartRequired'] = True
            job['finishedAt'] = time.time()
        _set_progress(job, phase='done', percent=100,
                      message='Migration complete. Restart to activate TofuDB.')
        logger.info('[DatabasePanel] sqlite→tofudb migration complete')
    except _MigrationCancelled:
        if process is not None and process.poll() is None:
            process.terminate()
        _end_migration_gate()
        with _lock:
            owns_target = bool(job.get('ownsTarget'))
            switched = bool(job.get('switched'))
        _cleanup_migration_artifacts(switched=switched) if owns_target else None
        with _lock:
            job['state'] = 'cancelled'
            job['error'] = ''
            job['writesPaused'] = False
            job['restartRequired'] = False
            job['finishedAt'] = time.time()
        _set_progress(job, phase='cancelled', percent=0,
                      message='Migration abandoned; SQLite writes resumed.')
    except Exception as exc:  # noqa: BLE001 - job failure must surface
        if getattr(exc, 'code', '') == 'database_cancelled' or _cancelled(job):
            if process is not None and process.poll() is None:
                process.terminate()
            _end_migration_gate()
            with _lock:
                owns_target = bool(job.get('ownsTarget'))
                switched = bool(job.get('switched'))
            if owns_target:
                _cleanup_migration_artifacts(switched=switched)
            with _lock:
                job['state'] = 'cancelled'
                job['error'] = ''
                job['writesPaused'] = False
                job['restartRequired'] = False
                job['finishedAt'] = time.time()
            _set_progress(job, phase='cancelled', percent=0,
                          message='Migration abandoned; SQLite writes resumed.')
            return
        logger.warning('[DatabasePanel] migration failed: %s: %s',
                       type(exc).__name__, str(exc)[:400])
        if process is not None and process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
        _end_migration_gate()
        with _lock:
            owns_target = bool(job.get('ownsTarget'))
            switched = bool(job.get('switched'))
        if owns_target:
            _cleanup_migration_artifacts(switched=switched)
        with _lock:
            job['state'] = 'failed'
            job['error'] = (f'{getattr(exc, "code", type(exc).__name__)}: '
                            f'{str(exc)[:400]}')
            job['writesPaused'] = False
            job['restartRequired'] = False
            job['finishedAt'] = time.time()
            job['resumeSupported'] = False
        _set_progress(job, phase='failed', percent=0,
                      message=job['error'])


def request_switch(target: str, *, migrate: bool = False) -> dict[str, Any]:
    """Validate and apply a backend switch; returns restart instructions."""
    global _migration_job
    from lib.database_panel.probe import (
        EngineUnavailableError, configured_backend, resolve_tofudb_binary)

    target = (target or '').strip().lower()
    if target not in _VALID_BACKENDS:
        raise SwitchError('invalid_backend', f'unknown backend: {target!r}')
    current = configured_backend()
    if target == current:
        raise SwitchError('already_active', f'{target} is already active')

    snapshot = _job_snapshot()
    if snapshot is not None and snapshot['state'] in ('running', 'cancelling'):
        raise SwitchError('migration_running', 'a migration is already running')
    if snapshot is not None and snapshot['state'] == 'done':
        raise SwitchError(
            'migration_completed',
            'the migration is complete; restart to activate it or abandon it')

    notices: list[str] = []
    if target == 'tofudb':
        try:
            binary = resolve_tofudb_binary()
        except EngineUnavailableError as exc:
            raise SwitchError(exc.code, str(exc)) from exc
        snapshot = describe(full=True)
        sqlite_has_data = snapshot['sqlite']['hasData']
        authority_ready = snapshot['tofudb']['hasData']
        checkpoint = Path(data_root()) / _CHECKPOINT_NAME
        # Migration covers three shapes: no authority, an init-only empty
        # authority (safe to re-init), and a checkpoint-bound resume.  An
        # authority holding user content is always reused, never migrated
        # over.
        if migrate and sqlite_has_data and (
                not authority_ready or checkpoint.is_file()):
            job = {
                'id': uuid.uuid4().hex[:12],
                'state': 'running',
                'phase': 'prepare',
                'startedAt': time.time(),
                'finishedAt': 0.0,
                'error': '',
                'resumeSupported': False,
                'cancelRequested': False,
                'writesPaused': False,
                'restartRequired': False,
                'ownsTarget': False,
                'switched': False,
                'progress': {
                    'phase': 'prepare', 'percent': 0,
                    'message': 'Preparing the database migration',
                    'domain': '', 'rows': 0, 'total': 0,
                },
            }
            with _lock:
                _migration_job = job
            threading.Thread(
                target=_run_migration, args=(job, binary),
                name='database-panel-migration', daemon=True).start()
            return {
                'ok': True, 'backend': target, 'restartRequired': False,
                'migration': 'running', 'migrationId': job['id'],
                'notices': ['migration_then_restart'],
            }
        if checkpoint.is_file():
            raise SwitchError(
                'migration_required',
                'a migration checkpoint exists; resume the migration before switching')
        if authority_ready:
            notices.append('tofudb_authority_reused')
        elif sqlite_has_data:
            raise SwitchError(
                'migration_required',
                'existing SQLite data must be migrated before switching to TofuDB')
        _write_backend_env('tofudb')
        return {
            'ok': True, 'backend': target, 'restartRequired': True,
            'migration': 'none', 'notices': notices,
        }

    # target == 'sqlite': no TofuDB→SQLite export exists; the native
    # authority stays untouched so switching back restores it.
    if describe(full=True)['tofudb']['hasData']:
        notices.append('tofudb_data_retained')
    _write_backend_env('sqlite')
    return {
        'ok': True, 'backend': target, 'restartRequired': True,
        'migration': 'none', 'notices': notices,
    }
