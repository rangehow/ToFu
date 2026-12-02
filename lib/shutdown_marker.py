"""lib/shutdown_marker.py — Clean-shutdown dirty-bit for OS-kill detection (pure-Rust backed)."""

from __future__ import annotations

import math
import os
import socket
import time
from typing import Any

from lib._core_lib_rust_bridge import call as _rust_call
from lib.json_store import locked_path, read_json, update_json_atomic, write_json_atomic
from lib.log import audit_log, get_logger
from lib.runtime.runtime_paths import data_root

logger = get_logger(__name__)

_MARKER_NAME = '.server_shutdown.json'
_BOOTS_NAME = '.server_boots.json'
_BOOTS_KEEP = 50

_STORM_THRESHOLD = int(os.environ.get('TOFU_RESTART_STORM_THRESHOLD', '5') or 5)
_STORM_WINDOW_SECS = float(os.environ.get('TOFU_RESTART_STORM_WINDOW_SECS', '120') or 120)

CLEAN_REASONS = frozenset({'manual', 'signal', 'restart', 'memory_recycle'})
_SIGNAL_PRESERVES_REASONS = frozenset({'manual', 'restart', 'memory_recycle'})

VERDICT_FIRST_BOOT = 'first_boot'
VERDICT_CLEAN = 'clean'
VERDICT_UNCLEAN = 'unclean'

_this_process_report: dict[str, Any] | None = None


def marker_path() -> str:
    return os.path.join(data_root(), _MARKER_NAME)


def _read_marker() -> dict[str, Any] | None:
    data = read_json(marker_path(), default=None)
    return data if isinstance(data, dict) else None


def classify_previous_shutdown() -> dict[str, Any]:
    return dict(_rust_call('shutdown.classify_marker', {
        'marker': _read_marker(), 'now': float(time.time()),
    }, sanitize=True, strict=False))


def arm(pid: int | None = None) -> None:
    pid = pid if pid is not None else os.getpid()
    try:
        with locked_path(marker_path()):
            write_json_atomic(marker_path(), {
                'state': 'running', 'pid': pid, 'host': socket.gethostname(),
                'boot_ts': time.time(), 'reason': 'boot',
            }, fsync=True)
        logger.debug('[shutdown_marker] armed (pid=%d)', pid)
    except OSError as e:
        logger.warning('[shutdown_marker] arm failed (non-fatal): %s', e)


def mark_clean(reason: str = 'signal') -> None:
    if reason not in CLEAN_REASONS:
        logger.debug('[shutdown_marker] non-standard clean reason %r → recorded as-is', reason)
    recorded_reason = reason

    def _write_marker(current: Any) -> dict[str, Any]:
        nonlocal recorded_reason
        res = _rust_call('shutdown.mark_clean_doc', {
            'current': current, 'reason': str(reason), 'pid': os.getpid(),
            'host': socket.gethostname(), 'now': float(time.time()),
        }, sanitize=True, strict=False)
        recorded_reason = str(res['recorded_reason'])
        return res['document']

    try:
        update_json_atomic(marker_path(), _write_marker, default=None, fsync=True)
        logger.info('[shutdown_marker] marked clean (reason=%s)', recorded_reason)
    except OSError as e:
        logger.warning('[shutdown_marker] mark_clean failed (non-fatal): %s', e)


def mark_drained(reason: str = 'signal') -> bool:
    def _write_marker(current: Any) -> Any:
        return _rust_call('shutdown.mark_drained_doc', {
            'current': current, 'reason': str(reason), 'pid': os.getpid(),
            'host': socket.gethostname(), 'now': float(time.time()),
        }, sanitize=True, strict=False)

    try:
        result = update_json_atomic(marker_path(), _write_marker, default=None, fsync=True)
    except OSError as e:
        logger.warning('[shutdown_marker] mark_drained failed (non-fatal): %s', e)
        return False
    clean = isinstance(result, dict) and result.get('state') == 'clean'
    logger.info('[shutdown_marker] drained (marker %s)', result.get('reason') if clean else 'unchanged')
    return clean


def _boots_path() -> str:
    return os.path.join(data_root(), _BOOTS_NAME)


def record_boot(ts: float | None = None, *, crashed: bool = False) -> list[float]:
    try:
        stamp = float(ts if ts is not None else time.time())
    except (TypeError, ValueError) as e:
        logger.warning('[shutdown_marker] invalid boot timestamp ignored: %s', e)
        return []
    if not math.isfinite(stamp):
        logger.warning('[shutdown_marker] non-finite boot timestamp ignored: %r', stamp)
        return []
    outcome: list[float] = []

    def _append(raw):
        res = _rust_call('shutdown.append_boot', {
            'raw': raw, 'stamp': stamp, 'crashed': bool(crashed), 'keep': _BOOTS_KEEP,
        }, sanitize=True, strict=False)
        outcome[:] = [float(x) for x in res['crash_boots']]
        return res['boots']

    try:
        update_json_atomic(_boots_path(), _append, default=[], fsync=True)
    except OSError as e:
        logger.warning('[shutdown_marker] record_boot write failed (non-fatal): %s', e)
    return outcome


def is_restart_storm(boots: list[float] | None = None, *, now: float | None = None) -> bool:
    now = now if now is not None else time.time()
    if boots is None:
        raw = read_json(_boots_path(), default=None)
        boots = raw if isinstance(raw, list) else []
    return bool(_rust_call('shutdown.is_restart_storm', {
        'boots': boots, 'now': float(now),
        'window_secs': float(_STORM_WINDOW_SECS), 'threshold': int(_STORM_THRESHOLD),
    }, sanitize=True, strict=False))


def report_and_arm() -> dict[str, Any]:
    global _this_process_report
    if _this_process_report is not None:
        return dict(_this_process_report)
    cls = classify_previous_shutdown()
    verdict = cls['verdict']
    if verdict == VERDICT_UNCLEAN:
        logger.error(
            '[shutdown_marker] PREVIOUS EXIT WAS UNCLEAN — the last server '
            'process (pid=%s host=%s) died WITHOUT a graceful shutdown '
            '(untrappable OS SIGKILL/OOM or hard crash). Interrupted turns '
            'from that process will be recovered and tagged "killed".',
            cls.get('prev_pid'), cls.get('prev_host'))
        audit_log('unclean_shutdown_detected',
                  prev_pid=cls.get('prev_pid'), prev_host=cls.get('prev_host'),
                  age_secs=cls.get('age_secs'))
    elif verdict == VERDICT_CLEAN:
        logger.info('[shutdown_marker] previous exit was clean (reason=%s)', cls.get('reason'))
    else:
        logger.info('[shutdown_marker] no prior shutdown marker (first boot on this data dir)')
    try:
        crashed = verdict == VERDICT_UNCLEAN
        boots = record_boot(crashed=crashed)
        cls['restart_storm'] = crashed and is_restart_storm(boots)
        if cls['restart_storm']:
            logger.error(
                '[shutdown_marker] RESTART STORM detected (>=%d crash boots within %ds) '
                '— killed-turn auto-recovery will STAND DOWN to avoid a '
                'thundering-herd re-dispatch that worsens the crash loop.',
                _STORM_THRESHOLD, int(_STORM_WINDOW_SECS))
            audit_log('restart_storm_detected',
                      threshold=_STORM_THRESHOLD, window_secs=_STORM_WINDOW_SECS)
    except Exception as e:
        logger.warning('[shutdown_marker] boot-ring/storm check failed (non-fatal): %s', e)
        cls['restart_storm'] = False
    arm()
    _this_process_report = dict(cls)
    return cls


__all__ = [
    'CLEAN_REASONS', 'VERDICT_FIRST_BOOT', 'VERDICT_CLEAN', 'VERDICT_UNCLEAN',
    'marker_path', 'classify_previous_shutdown', 'arm', 'mark_clean', 'mark_drained',
    'report_and_arm', 'record_boot', 'is_restart_storm',
]
