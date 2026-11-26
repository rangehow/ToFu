"""A task waiting on a provider-named quota/limit window.

Entry points: :func:`provider_wait` (publish for the duration of one hold),
:func:`live_provider_wait` (the active marker, or ``None`` once its provider
deadline passed), :func:`provider_wait_snapshot` (bounded public projection) and
:func:`wait_phase_fields` (the user-visible phase frame).

This module owns the *task state*; the blocking wait stays with the dispatcher
owner that understands the provider's gate (``_await_gate_openings`` and
``_wait_for_paced_send``). A wait is published only for a hold the provider
itself named -- ``Retry-After``, a reset header, ``resets_at``/``resets_in_seconds``
or the pacing lane's provider hold. ``until`` is therefore never a locally
chosen threshold.

Why this is not just a heartbeat: the stuck-task reaper must be able to tell a
three-hour quota window from a wedged worker before either clock expires. The
marker is positive evidence published by the owner of the wait; while it is
live, ``explained_wait`` names ``'provider'`` and the reaper stamps the silence
instead of reaping. Once ``until`` passes, normal silence judging resumes, so a
worker that never resumes after its provider window is still reaped after one
silence threshold.

Cost: one dict per waiting task, one blocked waiter thread (already assigned to
the task) and no model call, token, timer or polling loop. A phase frame is
emitted only when the hold could outlive the reaper's own silence threshold,
reusing that existing contract rather than adding a knob.

Every dispatch wait slice also beats the current task's ordinary liveness clock
(:func:`note_dispatch_wait`); the marker adds the provider's own deadline on
top. :func:`provider_wait_publisher` and :func:`current_provider_wait_scope`
let the LLM dispatch layer bind a wait to the invocation it runs inside,
without a per-call task argument.
"""
from __future__ import annotations

from contextlib import contextmanager
import math
import time

from lib.log import get_logger

logger = get_logger(__name__)

PROVIDER_WAIT_KEY = '_providerWait'
QUOTA_WAIT_DETAIL_KEY = 'stream.phase.waitingQuotaReset'
QUOTA_WAIT_ACTION_DETAIL_KEY = 'stream.phase.waitingQuotaResetAction'


def _bounded(value, limit: int = 200) -> str:
    return str(value or '')[:limit]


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


def provider_wait_detail(marker: dict, *, elapsed: float = 0) -> str:
    """Legacy English fallback for the wait frame (localized clients use the key)."""
    model = _bounded(marker.get('model')) or 'model'
    clock = format_reset_clock(float(marker['until']))
    detail = (
        f'{model} reached its upstream usage/quota limit — waiting for the '
        f'provider window to reset at {clock} ({max(0, int(elapsed))}s so far). '
        f'The task continues automatically; no action is needed.'
    )
    if marker.get('action'):
        hint = (_bounded(marker.get('action_hint'))
                or 'recharge or upgrade the provider plan')
        detail += (
            f' To resume sooner: {hint}. The task keeps waiting either way '
            f'and continues at the reset.'
        )
    return detail


def wait_phase_fields(marker: dict, *, elapsed: float = 0):
    """``(detail, detailKey, detailArgs)`` for one provider-wait phase frame."""
    clock = format_reset_clock(float(marker['until']))
    fields = {
        'model': _bounded(marker.get('model')) or 'model',
        'elapsed': max(0, int(elapsed)),
        'until': clock,
    }
    key = (QUOTA_WAIT_ACTION_DETAIL_KEY if marker.get('action')
           else QUOTA_WAIT_DETAIL_KEY)
    return provider_wait_detail(marker, elapsed=elapsed), key, fields


def _should_announce(seconds: float) -> bool:
    """Whether this hold can outlive the reaper's existing silence bound.

    Reuses the liveness contract's own threshold (never a new knob); a short
    provider hold still publishes the marker but needs no phase frame because
    the retry HUD already reports it.
    """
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
                  action_hint: str = '', announce: bool = True):
    """Publish ``task`` as waiting on a provider-named hold for ``seconds``.

    ``seconds`` is the provider's reset/hold duration. The marker is removed
    when the scope exits (the hold opened, or the waiter gave up); a waiter
    that never resumes leaves it to expire at ``until``, where the ordinary
    silence judgement applies again. Yields the marker (or ``None`` when the
    wait is not a positive finite duration).
    """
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
    marker = {
        'reason': _bounded(reason, 32) or 'provider_window',
        'model': _bounded(model),
        'provider': _bounded(provider),
        'since': now,
        'until': now + seconds,
        'action': _bounded(action, 32),
        'action_hint': _bounded(action_hint),
    }
    task[PROVIDER_WAIT_KEY] = marker
    # Positive liveness evidence at entry, without a periodic beat: the
    # reaper reads the marker itself while the hold is live.
    task['_dispatch_heartbeat'] = now
    if announce and _should_announce(seconds):
        _append_wait_phase(task, marker)
    try:
        yield marker
    finally:
        if task.get(PROVIDER_WAIT_KEY) is marker:
            task.pop(PROVIDER_WAIT_KEY, None)
        task['_dispatch_heartbeat'] = time.time()


def provider_wait_publisher(task: dict):
    """Return a dispatch-shaped publisher bound to ``task``.

    The signature matches ``_provider_wait_scope`` in ``llm_dispatch``; the
    result is a context-manager factory, not a running wait.
    """
    def _publish(seconds, *, reason='', cause=None, announce=True):
        cause = cause if isinstance(cause, dict) else {}
        return provider_wait(
            task, seconds,
            reason=cause.get('reason') or reason,
            model=cause.get('model') or '',
            provider=cause.get('provider') or '',
            action=cause.get('action') or '',
            action_hint=cause.get('action_hint') or '',
            announce=announce,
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
    """Beat the current task's dispatch clock for one live dispatch wait slice.

    Called by the dispatcher's own wait loops while they are running. A loop
    that wedges stops beating, so this never grants immunity to a dead worker;
    a provider-named hold additionally publishes the marker with its deadline.
    """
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
    since = float(marker.get('since') or now)
    until = float(marker['until'])
    return {
        'reason': marker.get('reason') or '',
        'model': marker.get('model') or '',
        'provider': marker.get('provider') or '',
        'since': since,
        'until': until,
        'secondsRemaining': max(0.0, round(until - now, 1)),
        'requiresUserAction': bool(marker.get('action')),
        'action': marker.get('action') or '',
        'detail': provider_wait_detail(marker, elapsed=max(0.0, now - since)),
    }


__all__ = [
    'PROVIDER_WAIT_KEY', 'QUOTA_WAIT_ACTION_DETAIL_KEY', 'QUOTA_WAIT_DETAIL_KEY',
    'current_provider_wait_scope', 'format_reset_clock', 'live_provider_wait',
    'note_dispatch_wait', 'provider_wait', 'provider_wait_detail',
    'provider_wait_publisher', 'provider_wait_snapshot', 'wait_phase_fields',
    'wait_will_announce',
]
