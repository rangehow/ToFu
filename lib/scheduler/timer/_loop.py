"""lib/scheduler/timer/_loop.py — Continuation dispatch + background poll loop (Rust-planned)."""

from __future__ import annotations

import asyncio
import time
from dataclasses import dataclass
from datetime import datetime
from typing import Any, Literal

from lib.log import get_logger
from lib.scheduler._rust_bridge import call as _rust_call

from ._crud import _get_timer_row, _timer_client
from ._lease import WATCHER_LEASE_TTL, claim_watcher_lease, release_watcher_lease, renew_watcher_lease
from ._poll import _increment_poll_count, _mark_exhausted, _record_poll, poll_timer
from ._runtime import TimerWatcherHandle, run_blocking, watcher_delay
from ._state import _active_timers, _timers_lock, remove_live_watcher

logger = get_logger(__name__)
_CONTINUATION_COMMAND_PREFIX = 'timer:'


def _clear_audit(timer_id: str) -> None:
    from ._poll import _reconcile_audit, _reconcile_audit_lock
    with _reconcile_audit_lock:
        _reconcile_audit.pop(timer_id, None)


def _mark_dispatch_failed(timer: dict[str, Any], reason: str, *, req: dict | None = None) -> None:
    timer_id, user_id = str(timer['id']), int(timer['user_id'])
    req = req or _rust_call('timer.prepare_dispatch_failed', {
        'timer_id': timer_id, 'user_id': user_id, 'reason': reason, 'now_iso': datetime.now().isoformat(),
    })
    try:
        changed = bool(_timer_client(write=True).command(req['operation'], req['payload'], req['command_id']).get('changed'))
    except Exception as exc:
        logger.error('[Timer:%s] Failed to persist dispatch failure: %s', timer_id, exc, exc_info=True)
        return
    if not changed:
        return
    remove_live_watcher(timer_id)
    _clear_audit(timer_id)
    from ._notify import notify_timer_changed
    notify_timer_changed('failed', user_id=user_id)


def continuation_command_id(timer_id: str) -> str:
    return str(_rust_call('timer.continuation_command_id', {'timer_id': timer_id}))


@dataclass(frozen=True, slots=True)
class TimerContinuationOutcome:
    kind: Literal["started", "steered", "queued", "retry", "closed"]
    task_id: str = ""
    queue_id: str = ""

    @property
    def accepted(self) -> bool:
        return self.kind in ("started", "steered", "queued")


def _execute_continuation(timer: dict[str, Any]) -> TimerContinuationOutcome:
    from lib.scheduler.conversation_dispatch import dispatch_scheduled_turn

    current = _get_timer_row(str(timer['id']), user_id=int(timer['user_id']))
    prep = _rust_call('timer.prepare_continuation_dispatch', {'timer': current, 'now_iso': datetime.now().isoformat()})
    if not prep['active']:
        return TimerContinuationOutcome('closed')
    timer_id, user_id, pfx = prep['timer_id'], prep['user_id'], prep['log_prefix']
    logger.info('%s 🚀 Executing continuation in conv=%s', pfx, prep['conv_id'])
    try:
        dispatch = dispatch_scheduled_turn(
            conversation_id=prep['conv_id'], user_message=prep['user_message'],
            tools_config=current.get('tools_config') or {}, user_id=user_id,
            command_id=prep['command_id'], log_prefix=pfx,
            config_overrides=prep['config_overrides'], inject_mode='steer')
    except Exception as exc:
        logger.error('%s Continuation dispatch unavailable: %s', pfx, exc, exc_info=True)
        return TimerContinuationOutcome('retry')

    resolved = _rust_call('timer.resolve_continuation_dispatch', {
        'timer_id': timer_id, 'user_id': user_id, 'disposition': dispatch.disposition,
        'agentic_task_id': dispatch.task_id or '', 'now_iso': datetime.now().isoformat(),
    })
    if resolved['action'] == 'retry':
        return TimerContinuationOutcome('retry')
    if resolved['action'] == 'terminal_failed':
        logger.error('%s Terminal continuation failure: %s', pfx, resolved['reason'])
        _mark_dispatch_failed(current, resolved['reason'], req=resolved['update'])
        return TimerContinuationOutcome('closed')
    req, delivery = resolved['update'], str(resolved['delivery'])
    try:
        if not _timer_client(write=True).command(req['operation'], req['payload'], req['command_id']).get('changed'):
            return TimerContinuationOutcome('closed')
        from ._notify import notify_timer_changed
        notify_timer_changed('triggered', user_id=user_id)
    except Exception as e:
        logger.error('%s Failed to mark timer as triggered: %s', pfx, e, exc_info=True)
        return TimerContinuationOutcome('retry')
    remove_live_watcher(timer_id)
    logger.info('%s Continuation delivered (%s)', pfx, delivery)
    return TimerContinuationOutcome(delivery, task_id=dispatch.task_id, queue_id=dispatch.queue_id)


def record_requeued_continuation(command_id: str, *, user_id: int) -> bool:
    req = _rust_call('timer.prepare_requeued_update', {
        'command_id': command_id, 'user_id': int(user_id), 'now_iso': datetime.now().isoformat(),
    })
    if req is None:
        return False
    try:
        changed = bool(_timer_client(write=True).command(req['operation'], req['payload'], req['command_id']).get('changed'))
    except Exception as exc:
        logger.warning('[Timer:%s] Re-queued continuation receipt not recorded: %s', req['timer_id'], exc, exc_info=True)
        return False
    if changed:
        from ._notify import notify_timer_changed
        notify_timer_changed('progress', user_id=int(user_id))
        logger.info('[Timer:%s] Steered continuation re-queued as the next turn', req['timer_id'])
    return changed


def _poll_decision(ready: bool, parse_error: bool, poll_model: str) -> str:
    return str(_rust_call('timer.poll_decision', {
        'ready': bool(ready), 'parse_error': bool(parse_error), 'poll_model': str(poll_model or ''),
    }))


@dataclass(frozen=True, slots=True)
class TimerCheckOutcome:
    decision: str
    reason: str = ''
    delivery: TimerContinuationOutcome | None = None


def check_timer_now(timer_id: str, *, user_id: int) -> TimerCheckOutcome | None:
    from lib.storage import StorageError
    timer = _get_timer_row(timer_id, user_id=user_id)
    step = _rust_call('timer.plan_poll_step', {'timer': timer})
    if step['action'] == 'closed':
        return None
    if step['action'] == 'exhausted':
        _mark_exhausted(timer_id, user_id=user_id)
        return None
    if step['action'] == 'deliver_ready':
        return TimerCheckOutcome('ready', step['reason'], _execute_continuation(timer))
    poll_id = step['poll_id']
    try:
        ready, reason, tokens_used, _skipped, parse_error, cmd_output, poll_model, _trace, raw_content = poll_timer(timer_id, user_id=user_id)
        decision, raw_output = _poll_decision(ready, parse_error, poll_model), (raw_content if parse_error else '')
    except Exception as exc:
        logger.error('[Timer:%s] Manual check %s error: %s', timer_id, poll_id, exc, exc_info=True)
        err = _rust_call('timer.format_poll_exception', {'error': str(exc)})
        decision, reason, tokens_used, cmd_output, poll_model, raw_output = err['decision'], err['reason'], 0, '', '', err['raw_output']
    try:
        _record_poll(timer_id, decision, reason, tokens_used, cmd_output, poll_model, poll_id=poll_id, raw_output=raw_output, user_id=user_id)
    except StorageError as exc:
        if exc.code != 'database_conflict':
            raise
        logger.info('[Timer:%s] Manual check %s lost the poll number to a concurrent poll', timer_id, poll_id)
    logger.info('[Timer:%s] Manual check %s: %s — %s', timer_id, poll_id, decision, reason[:80])
    timer = _get_timer_row(timer_id, user_id=user_id)
    if not timer or timer.get('status') != 'active':
        return None
    if timer.get('last_poll_decision') != 'ready':
        return TimerCheckOutcome(str(timer.get('last_poll_decision') or decision), str(timer.get('last_poll_reason') or ''))
    return TimerCheckOutcome('ready', str(timer.get('last_poll_reason') or ''), _execute_continuation(timer))


async def _sleep_with_lease(tid: str, token: str, seconds: float) -> bool:
    deadline = time.monotonic() + seconds
    while (remaining := deadline - time.monotonic()) > 0:
        if not await watcher_delay(min(remaining, WATCHER_LEASE_TTL / 3.0)):
            return False
        with _timers_lock:
            if tid not in _active_timers:
                return False
        if not await run_blocking(renew_watcher_lease, tid, token):
            logger.info('[Timer:%s] Watcher lease taken over by another replica — stopping local watcher', tid)
            return False
    return True


def start_timer_loop(timer_id: str, *, user_id: int) -> bool:
    timer = _get_timer_row(timer_id, user_id=user_id)
    if not timer:
        logger.error('[Timer:%s] Cannot start loop — timer not found', timer_id)
        return
    lease_token = claim_watcher_lease(timer_id)
    if lease_token is None:
        logger.info('[Timer:%s] Watcher lease held by another replica — not starting a local watcher', timer_id)
        return False

    async def _loop():
        tid, poll_interval, max_polls = timer_id, timer['poll_interval'], timer['max_polls']
        logger.info('[Timer:%s] Poll loop started (interval=%ds, max_polls=%d)', tid, poll_interval, max_polls)
        while True:
            with _timers_lock:
                if tid not in _active_timers:
                    break
            if not await _sleep_with_lease(tid, lease_token, poll_interval):
                break
            with _timers_lock:
                if tid not in _active_timers:
                    break
            current = await run_blocking(_get_timer_row, tid, user_id=user_id)
            step = _rust_call('timer.plan_poll_step', {'timer': current, 'max_polls_override': max_polls})
            action = step['action']
            if action == 'closed':
                logger.info('[Timer:%s] Status is %s — stopping poll loop', tid, step['status'])
                break
            if action == 'deliver_ready':
                if (await run_blocking(_execute_continuation, current)).kind != 'retry':
                    break
                continue
            if action == 'exhausted':
                if await run_blocking(_mark_exhausted, tid, user_id=user_id):
                    break
                continue
            poll_id = step['poll_id']
            try:
                ready, reason, tokens_used, skipped, parse_error, cmd_output, poll_model, _trace, raw_content = await run_blocking(poll_timer, tid, user_id=user_id)
            except Exception as e:
                logger.error('[Timer:%s] Poll %s error: %s', tid, poll_id, e, exc_info=True)
                err = _rust_call('timer.format_poll_exception', {'error': str(e)})
                try:
                    await run_blocking(_record_poll, tid, err['decision'], err['reason'], 0, poll_id=poll_id, raw_output=err['raw_output'], user_id=user_id)
                except Exception as pe:
                    logger.warning('[Timer:%s] Poll error could not cross durability boundary; retrying: %s', tid, pe)
                continue
            if skipped:
                try:
                    await run_blocking(_increment_poll_count, tid, 'skipped', 'output unchanged', user_id=user_id)
                except Exception as pe:
                    logger.warning('[Timer:%s] Skipped poll could not advance durably; retrying: %s', tid, pe)
                continue
            decision = _poll_decision(ready, parse_error, poll_model)
            try:
                await run_blocking(_record_poll, tid, decision, reason, tokens_used, cmd_output, poll_model,
                                   poll_id=poll_id, raw_output=(raw_content if parse_error else ''), user_id=user_id)
            except Exception as pe:
                logger.warning('[Timer:%s] Poll result could not commit atomically; retrying: %s', tid, pe)
                continue
            logger.info('[Timer:%s] Poll %s: %s — %s (tokens=%d, model=%s)', tid, poll_id, decision, reason[:80], tokens_used, poll_model or '?')
            if ready:
                outcome = await run_blocking(_execute_continuation, current)
                if outcome.kind != 'retry':
                    logger.info('[Timer:%s] Continuation settled: %s %s', tid, outcome.kind, outcome.task_id or outcome.queue_id)
                    break
                latest = await run_blocking(_get_timer_row, tid, user_id=user_id)
                if not latest or latest.get('status') != 'active':
                    break
        logger.info('[Timer:%s] Poll loop ended', tid)

    async def _run_owned_loop():
        try:
            await _loop()
        except asyncio.CancelledError:
            logger.info('[Timer:%s] Watcher stopped; owned calls have settled', timer_id)
        except Exception:
            logger.exception('[Timer:%s] Watcher stopped unexpectedly; durable state remains available for resume', timer_id)
        finally:
            with _timers_lock:
                if _active_timers.get(timer_id) is t:
                    _active_timers.pop(timer_id, None)
            _clear_audit(timer_id)
            await run_blocking(release_watcher_lease, timer_id, lease_token, _allow_stopping=True)

    try:
        t = TimerWatcherHandle(target=_run_owned_loop, name=f'timer-poll-{timer_id}')
    except Exception:
        release_watcher_lease(timer_id, lease_token)
        raise
    with _timers_lock:
        if timer_id in _active_timers:
            release_watcher_lease(timer_id, lease_token)
            return False
        _active_timers[timer_id] = t
    try:
        t.start()
    except Exception:
        with _timers_lock:
            if _active_timers.get(timer_id) is t:
                _active_timers.pop(timer_id, None)
        release_watcher_lease(timer_id, lease_token)
        raise
    logger.info('[Timer:%s] Background poll watcher started', timer_id)
    return True


def resume_active_timers() -> int:
    import lib.scheduler.timer as _timer_pkg
    try:
        count = 0
        for timer in _timer_client().query('timer.active.list_all', {'limit': 0}):
            tid = timer['id']
            with _timers_lock:
                if tid in _active_timers:
                    continue
            if _timer_pkg.start_timer_loop(tid, user_id=int(timer['user_id'])) is not False:
                count += 1
                logger.info('[Timer:%s] Resumed on server startup', tid)
        return count
    except Exception as e:
        logger.warning('[Timer] Failed to resume active timers: %s', e, exc_info=True)
        raise


def get_active_timer_count(*, user_id: int) -> int:
    return int(_timer_client().query('timer.active.count', {'user_id': int(user_id)}))
