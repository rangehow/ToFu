"""A task waiting on a provider limit or a scheduled capacity check.

Pure wait-marker shaping, phase framing, and snapshot projection run single-path
in Rust (`tofu-tasks-core::execution_and_rounds`).
"""
from __future__ import annotations

from contextlib import contextmanager
import math
import time

from lib.log import get_logger
from lib.tasks_pkg import _core_rust_bridge as _bridge

logger = get_logger(__name__)

PROVIDER_WAIT_KEY = '_providerWait'
QUOTA_WAIT_DETAIL_KEY = 'stream.phase.waitingQuotaReset'
QUOTA_WAIT_ACTION_DETAIL_KEY = 'stream.phase.waitingQuotaResetAction'
QUOTA_RECOVERY_DETAIL_KEY = 'stream.phase.waitingQuotaRecovery'
_TERMINAL_STATUSES = frozenset({'done', 'error', 'aborted', 'interrupted'})


def _publishable(task) -> bool:
    return (isinstance(task, dict)
            and str(task.get('status') or '') not in _TERMINAL_STATUSES)


def format_reset_clock(until: float, *, now: float | None = None) -> str:
    """Local wall-clock label for a provider reset (date only across days)."""
    now = time.time() if now is None else now
    if time.localtime(until)[:3] != time.localtime(now)[:3]:
        return time.strftime('%m-%d %H:%M', time.localtime(until))
    return time.strftime('%H:%M', time.localtime(until))


def live_provider_wait(task, now: float | None = None) -> dict | None:
    """The active provider-wait marker, or ``None`` once its deadline passed."""
    if not isinstance(task, dict):
        return None
    marker = task.get(PROVIDER_WAIT_KEY)
    if not isinstance(marker, dict):
        return None
    try:
        until = float(marker.get('until'))
    except (TypeError, ValueError):
        return None
    if not math.isfinite(until):
        return None
    now = time.time() if now is None else now
    return marker if until > now else None


def _reset_clock_for(marker: dict) -> str:
    if not marker.get('providerNamed', True):
        return ''
    return format_reset_clock(float(marker.get('providerResetAt') or marker['until']))


def provider_wait_detail(marker: dict, *, elapsed: float = 0) -> str:
    """Legacy English fallback for the wait frame."""
    return str(_bridge.call(
        'execution_and_rounds.provider_wait_detail',
        {'marker': dict(marker), 'clock': _reset_clock_for(marker), 'elapsed': float(elapsed)},
        sanitize=True,
    ))


def wait_phase_fields(marker: dict, *, elapsed: float = 0):
    """``(detail, detailKey, detailArgs)`` for one provider-wait phase frame."""
    res = _bridge.call(
        'execution_and_rounds.wait_phase_fields',
        {'marker': dict(marker), 'clock': _reset_clock_for(marker), 'elapsed': float(elapsed)},
        sanitize=True,
    )
    return res['detail'], res['detailKey'], res['detailArgs']


def _should_announce(seconds: float) -> bool:
    from lib.tasks_pkg.liveness import stall_threshold_seconds
    max_silent = stall_threshold_seconds()
    return max_silent > 0 and seconds >= max_silent


def wait_will_announce(seconds) -> bool:
    """Whether a hold of ``seconds`` will publish its own phase frame."""
    try:
        seconds = float(seconds)
    except (TypeError, ValueError):
        return False
    return math.isfinite(seconds) and seconds > 0 and _should_announce(seconds)


@contextmanager
def provider_wait(task, seconds, *, reason: str = '', model: str = '',
                  provider: str = '', action: str = '',
                  action_hint: str = '', announce: bool = True,
                  provider_named: bool = True, dispatch_recovery: bool = False,
                  provider_reset_at: float | None = None):
    """Publish a provider hold or a scheduled capacity check for ``seconds``."""
    if not _publishable(task):
        yield None
        return
    try:
        seconds = float(seconds)
    except (TypeError, ValueError):
        seconds = 0.0
    if not math.isfinite(seconds) or seconds <= 0:
        yield None
        return
    now = time.time()
    marker = _bridge.call(
        'execution_and_rounds.build_provider_wait_marker',
        {
            'seconds': seconds,
            'now': now,
            'reason': str(reason or ''),
            'model': str(model or ''),
            'provider': str(provider or ''),
            'action': str(action or ''),
            'action_hint': str(action_hint or ''),
            'provider_named': bool(provider_named),
            'provider_reset_at': provider_reset_at,
        },
    )
    task[PROVIDER_WAIT_KEY] = marker
    task['_dispatch_heartbeat'] = now
    if announce and (dispatch_recovery or not provider_named or _should_announce(seconds)):
        _append_wait_phase(task, marker)
    try:
        yield marker
    finally:
        if task.get(PROVIDER_WAIT_KEY) is marker:
            task.pop(PROVIDER_WAIT_KEY, None)
        task['_dispatch_heartbeat'] = time.time()


def provider_wait_publisher(task: dict, *, model: str = ''):
    """Return a dispatch-shaped publisher bound to ``task``."""
    def _publish(seconds, *, reason='', cause=None, announce=True):
        cause = cause if isinstance(cause, dict) else {}
        return provider_wait(
            task, seconds,
            reason=cause.get('reason') or reason,
            model=cause.get('model') or model,
            provider=cause.get('provider') or '',
            action=cause.get('action') or '',
            action_hint=cause.get('action_hint') or '',
            announce=announce,
            provider_named=bool(cause.get('provider_named', True)),
            dispatch_recovery=bool(cause.get('dispatch_recovery')),
            provider_reset_at=cause.get('provider_reset_at'),
        )
    return _publish


def current_provider_wait_scope():
    """Publisher for the invocation this thread/context is executing, or None."""
    from lib.tasks_pkg.task_scope import current_task
    task = current_task()
    if not _publishable(task):
        return None
    return provider_wait_publisher(task)


def note_dispatch_wait() -> None:
    """Beat the current task's dispatch clock for one live dispatch wait slice."""
    from lib.tasks_pkg.task_scope import current_task
    task = current_task()
    if _publishable(task):
        task['_dispatch_heartbeat'] = time.time()


def _append_wait_phase(task: dict, marker: dict) -> None:
    """Publish the wait frame; a presentation failure never breaks the wait."""
    try:
        from lib.agent_core.events import Phase, build_phase
        from lib.tasks_pkg.manager._events import append_event

        detail, detail_key, detail_args = wait_phase_fields(marker)
        append_event(task, build_phase(
            Phase.WAITING_MODEL,
            detail=detail,
            detailKey=detail_key,
            detailArgs=detail_args,
            model=marker.get('model') or '',
        ))
    except Exception as exc:
        logger.debug('[provider-wait] phase publish failed: %s', exc)


def provider_wait_snapshot(task, now: float | None = None) -> dict | None:
    """Bounded public projection for the task-status/restart surfaces."""
    marker = live_provider_wait(task, now)
    if not marker:
        return None
    now = time.time() if now is None else now
    return _bridge.call(
        'execution_and_rounds.build_provider_wait_snapshot',
        {'marker': dict(marker), 'clock': _reset_clock_for(marker), 'now': float(now)},
        sanitize=True,
    )


__all__ = [
    'PROVIDER_WAIT_KEY', 'QUOTA_WAIT_ACTION_DETAIL_KEY', 'QUOTA_WAIT_DETAIL_KEY',
    'current_provider_wait_scope', 'format_reset_clock', 'live_provider_wait',
    'note_dispatch_wait', 'provider_wait', 'provider_wait_detail',
    'provider_wait_publisher', 'provider_wait_snapshot', 'wait_phase_fields',
    'wait_will_announce',
]
