"""Dual-path verified backup for the database panel."""

from __future__ import annotations

import os
from pathlib import Path
import shutil
import threading
import time
from typing import Any

from lib.error_envelope._rust_bridge import call as _rust_call, register_error_type
from lib.log import get_logger

logger = get_logger(__name__)
_LEDGER_NAME, _KEEP_COPIES = 'tofu-panel-backups.json', 2
_lock = threading.Lock()


class BackupError(RuntimeError):
    def __init__(self, code: str, message: str):
        super().__init__(message)
        self.code = code


register_error_type('BackupError', lambda resp, msg: BackupError(str(resp.get('code') or 'backup_failed'), msg))


def _call(op: str, **kw: Any) -> Any:
    return _rust_call(op, kw, sanitize=True)


def _fsync_dir(path: Path) -> None:
    _call('dbp_fsync_dir', path=str(path))


def _copy_durable(source: Path, target_dir: Path) -> Path:
    return Path(_call('dbp_backup_copy_durable', source=str(source), target_dir=str(target_dir)))


def _load_ledger(target_dir: Path) -> list[dict[str, Any]]:
    return _call('dbp_backup_load_ledger', target_dir=str(target_dir), ledger_name=_LEDGER_NAME)


def _prune(target_dir: Path, ledger: list[dict[str, Any]]) -> None:
    _call('dbp_backup_prune_ledger', target_dir=str(target_dir), ledger=ledger, keep_copies=_KEEP_COPIES, ledger_name=_LEDGER_NAME)


def run_backup(directory: str | None = None) -> dict[str, Any]:
    from lib.database_panel import config_store

    if not _lock.acquire(blocking=False):
        raise BackupError('backup_busy', 'a backup is already running')
    try:
        target_dir = Path(_call('dbp_backup_prepare_target', directory=directory or '', preferences=config_store.load_preferences(), home_dir=os.path.expanduser('~')))
        from lib.database_panel.switch import resolve_authority_path
        from lib.storage.service import get_storage_client
        from runtime_guards import storage_backup_timeout_seconds

        summary = get_storage_client(write=True).maintenance('system.backup', deadline=float(storage_backup_timeout_seconds()))
        validated = _call('dbp_backup_validate_summary', summary=summary)
        artifact, manifest = resolve_authority_path(validated['backup_raw']), resolve_authority_path(validated['manifest_raw'])
        plan = _call(
            'dbp_backup_mirror_or_plan', summary=summary, artifact_path=str(artifact), manifest_path=str(manifest),
            target_dir=str(target_dir), free_bytes=shutil.disk_usage(target_dir).free, now=time.time(),
            keep_copies=_KEEP_COPIES, ledger_name=_LEDGER_NAME,
        )
        if plan['kind'] == 'directory':
            try:
                shutil.copytree(artifact, Path(plan['destination']), ignore=shutil.ignore_patterns('gc-runs', '.new-*'))
            except OSError as exc:
                raise BackupError('snapshot_failed', f'native backup mirror failed: {exc}') from exc
            result = _call(
                'dbp_backup_finalize_directory', summary=summary, target_dir=str(target_dir),
                destination=plan['destination'], destination_name=plan['destination_name'],
                size=plan['size'], now=time.time(), keep_copies=_KEEP_COPIES, ledger_name=_LEDGER_NAME,
            )
        else:
            result = plan['result']
        config_store.record_last_backup(result)
        logger.info('[DatabasePanel] dual-path backup mirrored to %s (%d bytes)', target_dir, int(result.get('bytes') or 0))
        return result
    except Exception as exc:  # noqa: BLE001
        is_typed = isinstance(exc, BackupError)
        failure = _call('dbp_backup_failure_receipt', now=time.time(), directory=directory or '', is_backup_error=is_typed, code=exc.code if is_typed else '', exc_type=type(exc).__name__, message=str(exc))
        config_store.record_last_backup(failure['receipt'])
        if is_typed:
            raise
        raise BackupError(failure['raised_code'], failure['raised_message']) from exc
    finally:
        _lock.release()
