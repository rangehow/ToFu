"""Daily backup scheduler (thin daemon wrapper over Rust schedule evaluation)."""

from __future__ import annotations

import threading
import time
from typing import Any

from lib.error_envelope._rust_bridge import call as _rust_call
from lib.log import get_logger

logger = get_logger(__name__)
_TICK_S, _BACKUP_INTERVAL_S = 60.0, 24 * 60 * 60
_started = False
_thread: threading.Thread | None = None
_start_lock, _stop = threading.Lock(), threading.Event()


def _storage_ready() -> bool:
    try:
        from lib.storage.service import storage_status
        return bool(storage_status().get('ready'))
    except Exception as exc:  # noqa: BLE001
        logger.debug('probe storage readiness failed: %s', exc)
        return False


def _maybe_run_backup(preferences: dict[str, Any]) -> None:
    decision = _rust_call('dbp_maintenance_should_run_backup', {'preferences': preferences, 'now': time.time(), 'interval_s': _BACKUP_INTERVAL_S}, sanitize=True)
    if not decision['should_run'] or not _storage_ready():
        return
    from lib.database_panel import backup as backup_mod
    try:
        backup_mod.run_backup()
    except Exception as exc:  # noqa: BLE001
        logger.warning('[DatabasePanel] scheduled backup failed: %s: %s', type(exc).__name__, str(exc)[:200])


def _loop() -> None:
    while not _stop.wait(_TICK_S):
        try:
            from lib.database_panel import config_store
            _maybe_run_backup(config_store.load_preferences())
        except Exception as exc:  # noqa: BLE001 - the loop never dies
            logger.warning('[DatabasePanel] maintenance tick failed: %s: %s', type(exc).__name__, str(exc)[:200])


def start_maintenance() -> bool:
    global _started, _thread
    with _start_lock:
        if _started:
            return False
        _started = True
        _stop.clear()
        _thread = threading.Thread(target=_loop, name='database-panel-maintenance', daemon=True)
        _thread.start()
    logger.info('[DatabasePanel] maintenance thread started')
    return True


def stop_maintenance(timeout: float = 2.0) -> bool:
    global _started, _thread
    with _start_lock:
        _stop.set()
        thread = _thread
    if thread is None:
        return True
    thread.join(timeout)
    if thread.is_alive():
        return False
    with _start_lock:
        if _thread is thread:
            _thread, _started = None, False
    return True
