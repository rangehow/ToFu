"""Shared-key contention admission, backoff and recovery accounting (Rust-backed)."""

from __future__ import annotations

import asyncio
from contextlib import ExitStack, contextmanager, nullcontext
from dataclasses import replace
import math
import threading
import time

from lib.llm.diagnostic_timing import timed_stage
from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import get_logger

logger = get_logger('lib.llm_dispatch.api')

_DEFAULT_429_RETRY_DELAY_S = 0.3


def _opt_finite(v):
    if v is None:
        return None
    f = float(v)
    return f if math.isfinite(f) else None


def _shared_contention_retry_delay(dispatcher, slot, is_contention, log_prefix, *,
                                   per_credential: bool = False,
                                   retry_after_s: float | None = None) -> float:
    if not is_contention:
        return _DEFAULT_429_RETRY_DELAY_S
    note = getattr(dispatcher, 'note_shared_contention', None)
    if not callable(note):
        return _DEFAULT_429_RETRY_DELAY_S
    try:
        delay = float(note(slot, per_credential=per_credential, retry_after_s=retry_after_s))
        if callable(getattr(dispatcher, 'reserve_shared_contention_probe', None)):
            return 0.0
        if math.isfinite(delay) and delay >= 0:
            return max(_DEFAULT_429_RETRY_DELAY_S, delay)
    except Exception as exc:
        logger.debug('%s note_shared_contention failed: %s', log_prefix, exc)
    return _DEFAULT_429_RETRY_DELAY_S


def _shared_contention_admission_decision(dispatcher, slot):
    reserve_probe = getattr(dispatcher, 'reserve_shared_contention_probe', None)
    if not callable(reserve_probe):
        return 0.0, True, (), (), 0.0
    decision = reserve_probe(slot)
    v = _bridge.call('contention_validate_decision', {
        'mode': 'wait',
        'delay_s': _opt_finite(decision.delay_s),
        'admitted': bool(decision.admitted),
        'wait_s': _opt_finite(getattr(decision, 'wait_s', 0.0) or 0.0),
    })
    return (float(v['delay_s']), bool(v['admitted']),
            tuple(getattr(decision, 'openings', ())),
            tuple(getattr(decision, 'gates', ())), float(v['wait_s']))


def _shared_contention_immediate_admission(dispatcher, slot, log_prefix) -> float | None:
    reserve_now = getattr(dispatcher, 'reserve_shared_contention_probe_now', None)
    if not callable(reserve_now):
        return None
    try:
        decision = reserve_now(slot)
        v = _bridge.call('contention_validate_decision', {
            'mode': 'immediate',
            'delay_s': _opt_finite(decision.delay_s),
            'admitted': bool(decision.admitted),
        })
        return float(v['delay_s'])
    except Exception as exc:
        logger.debug('%s immediate shared-contention admission failed: %s', log_prefix, exc)
        return None


def _notify_wait_tick(wait_tick, cause: str, log_prefix: str) -> None:
    if wait_tick is None:
        return
    try:
        wait_tick(cause)
    except Exception as exc:
        logger.debug('%s wait tick raised: %s', log_prefix, exc)


def _note_dispatch_wait() -> None:
    try:
        from lib.tasks_pkg.provider_wait import note_dispatch_wait
        note_dispatch_wait()
    except Exception as exc:
        logger.debug('[Dispatch] task wait heartbeat unavailable: %s', exc)


def _current_task_publisher():
    try:
        from lib.tasks_pkg.provider_wait import current_provider_wait_scope
        return current_provider_wait_scope()
    except Exception as exc:
        logger.debug('[Dispatch] task wait publisher unavailable: %s', exc)
        return None


def _provider_wait_scope(state, seconds, *, cause: str, announce: bool = True,
                         model: str = '', provider: str = ''):
    factory = getattr(state, 'provider_wait_scope', None)
    if not callable(factory):
        factory = _current_task_publisher()
    try:
        seconds = float(seconds or 0.0)
    except (TypeError, ValueError):
        seconds = 0.0
    if not callable(factory) or not math.isfinite(seconds) or seconds <= 0:
        return nullcontext()
    try:
        cf = getattr(state, 'provider_wait_cause', None)
        cause_fields = dict(cf) if isinstance(cf, dict) else {}
        if model:
            cause_fields['model'] = model
        if provider:
            cause_fields['provider'] = provider
        scope = factory(seconds, reason=cause_fields.get('reason') or cause or 'provider_window',
                        cause=cause_fields or None, announce=announce)
    except Exception as exc:
        logger.debug('[Dispatch] provider wait publisher failed: %s', exc)
        return nullcontext()

    @contextmanager
    def _published():
        previous = float(getattr(state, 'provider_wait_until', 0.0) or 0.0)
        state.provider_wait_until = (
            time.time() + seconds if cause_fields.get('provider_named', True) else 0.0)
        try:
            with scope as value:
                yield value
        finally:
            state.provider_wait_until = previous

    return _published()


def _find_quota_wait(state, dispatcher, capability, *, prefer_model, strict_model):
    if state.active_quota is None:
        return None
    wait = dispatcher.quota_wait(
        state.active_quota, capability, prefer_model=prefer_model, strict_model=strict_model,
        exclude_models=state.eff_exclude_models(), exclude_keys=state.eff_exclude_keys(),
        exclude_pairs=state.eff_exclude_pairs())
    if wait is not None:
        state.note_quota_wait()
        if state.held_pairs:
            return replace(wait, repick_in=min(wait.sleep_seconds, state.held_probe_delay_s()))
    return wait


@contextmanager
def _quota_wait_scope(state, wait):
    prev_ann = list(state.quota.announced) if state.quota.announced is not None else None
    plan = _bridge.call('contention_plan_quota_wait_scope', {
        'sleep_seconds': float(wait.sleep_seconds),
        'reset_at': float(wait.reset_at) if wait.reset_at is not None else None,
        'now': float(time.time()),
        'model': str(wait.model),
        'provider': str(wait.provider),
        'reason': str(wait.reason),
        'action': str(wait.action),
        'provider_named': bool(wait.provider_named),
        'previous_announced': prev_ann,
    })
    if not plan.get('active'):
        yield 0.0
        return
    previous = state.provider_wait_cause
    state.provider_wait_cause = dict(plan['cause'])
    signature = tuple(plan['signature'])
    seconds = float(plan['seconds'])
    try:
        with _provider_wait_scope(state, seconds, cause=wait.reason, announce=bool(plan['announce'])):
            state.quota.announced = signature
            yield seconds
    finally:
        state.provider_wait_cause = previous


def _wait_for_quota(state, wait, abort_check):
    with _quota_wait_scope(state, wait) as seconds:
        if seconds:
            _await_gate_openings(wait.openings, seconds, state=state,
                                 abort_check=abort_check, abort_signal=state.quota.abort_signal,
                                 any_open=True)


async def _wait_for_quota_async(state, wait, abort_check):
    with _quota_wait_scope(state, wait) as seconds:
        if seconds:
            await _await_gate_openings_async(wait.openings, seconds, state=state,
                                             abort_check=abort_check,
                                             abort_signal=state.quota.abort_signal, any_open=True)


def _current_provider_hold(state, dispatcher, capability, *, exclude_models=None,
                           exclude_keys=None, exclude_pairs=None, prefer_model=None):
    now = time.time()
    try:
        until = float(getattr(state, 'provider_retry_at', 0.0) or 0.0)
    except (TypeError, ValueError):
        until = 0.0
    if not (math.isfinite(until) and until > now):
        read = getattr(dispatcher, 'provider_hold', None)
        disp_hold = None
        if callable(read):
            try:
                disp_hold = read(capability, exclude_models=exclude_models,
                                 exclude_keys=exclude_keys, exclude_pairs=exclude_pairs,
                                 prefer_model=prefer_model)
            except Exception as exc:
                logger.debug('[Dispatch] provider hold read failed: %s', exc)
    else:
        disp_hold = None
    cause = getattr(state, 'provider_wait_cause', None)
    plan = _bridge.call('contention_plan_provider_hold', {
        'now': float(now),
        'state_provider_retry_at': until if math.isfinite(until) else 0.0,
        'state_provider_wait_cause': dict(cause) if isinstance(cause, dict) else None,
        'dispatcher_hold': disp_hold,
        'announce': True,
    })
    return dict(plan['hold']) if isinstance(plan.get('hold'), dict) else None


@contextmanager
def _provider_hold_scope(state, hold, *, announce=True):
    plan = _bridge.call('contention_plan_provider_hold', {
        'now': float(time.time()),
        'state_provider_retry_at': 0.0,
        'state_provider_wait_cause': None,
        'dispatcher_hold': hold if isinstance(hold, dict) else None,
        'announce': bool(announce),
    })
    if not plan.get('active'):
        _note_dispatch_wait()
        yield False
        return
    seconds = float(plan['seconds'])
    cause = dict(plan['cause'])
    previous = getattr(state, 'provider_wait_cause', None)
    state.provider_wait_cause = cause
    try:
        from lib.tasks_pkg.provider_wait import wait_will_announce
        announced = bool(announce and wait_will_announce(seconds))
        with _provider_wait_scope(state, seconds, cause=cause['reason'], announce=announce,
                                  model=cause['model'], provider=cause['provider']):
            yield announced
    finally:
        state.provider_wait_cause = previous


def _defer_if_immediate_blocked(dispatcher, slot, state, log_prefix) -> float | None:
    delay_s = _shared_contention_immediate_admission(dispatcher, slot, log_prefix)
    if delay_s is None:
        return None
    if delay_s > 0:
        from lib.llm_dispatch._api_errors import DispatchSharedContentionDeferred
        raise DispatchSharedContentionDeferred(retry_after_s=delay_s)
    _pace_send_now(dispatcher, slot, state)
    return time.monotonic()


def _admit_or_defer_shared_contention(
        dispatcher, slot, sleep_fn, log_prefix, *, defer: bool,
        state, abort_check, wait_tick=None) -> float:
    if defer:
        immediate = _defer_if_immediate_blocked(dispatcher, slot, state, log_prefix)
        if immediate is not None:
            return immediate
    _wait_for_shared_contention_admission(
        dispatcher, slot, sleep_fn, log_prefix,
        state=state, abort_check=abort_check, wait_tick=wait_tick)
    ticket = _join_paced_send(dispatcher, slot, state)
    if ticket is not None:
        _wait_for_paced_send(ticket, state=state, abort_check=abort_check,
                             log_prefix=log_prefix, wait_tick=wait_tick)
    return time.monotonic()


async def _admit_or_defer_shared_contention_async(
        dispatcher, slot, *, state, abort_check, async_sleep_fn,
        log_prefix, defer: bool, wait_tick=None) -> float:
    if defer:
        immediate = _defer_if_immediate_blocked(dispatcher, slot, state, log_prefix)
        if immediate is not None:
            return immediate
    await _wait_for_shared_contention_admission_async(
        dispatcher, slot, state=state, abort_check=abort_check,
        async_sleep_fn=async_sleep_fn, log_prefix=log_prefix, wait_tick=wait_tick)
    ticket = _join_paced_send(dispatcher, slot, state)
    if ticket is not None:
        await _wait_for_paced_send_async(
            ticket, state=state, abort_check=abort_check,
            log_prefix=log_prefix, wait_tick=wait_tick)
    return time.monotonic()


def _log_admission_wait(log_prefix, started, gates, opened, *, state) -> None:
    if not gates:
        return
    log = logger.debug if getattr(state, 'holding_app_minute_limit', False) else logger.info
    log('%s [Dispatch] shared-contention admission wait %.2fs on %s (%s)',
        log_prefix, time.monotonic() - started,
        ', '.join(f'{p}/{c or "*"}:{m}' for p, c, m in gates),
        'gate opened' if opened else 'probe due')


@contextmanager
def _cancellable_opening(group, abort_signal):
    if len(group) == 1 and abort_signal is None:
        yield group[0]
        return
    wake = threading.Event()
    with ExitStack() as subs:
        for signal in group:
            subs.callback(signal.subscribe_event(wake).close)
        if abort_signal is not None:
            subs.callback(abort_signal.subscribe_event(wake).close)
        yield wake


@timed_stage('dispatcher_wait')
def _await_gate_openings(openings, seconds, *, state, abort_check,
                         wait_tick=None, wait_cause='', abort_signal=None, any_open=False) -> bool:
    from lib.llm import AbortedError
    from lib.llm._transport import ABORT_POLL_INTERVAL_S
    started = time.monotonic()
    deadline = started + seconds
    try:
        for group in ((openings,) if any_open else ((o,) for o in openings)):
            with _cancellable_opening(group, abort_signal) as wake:
                while not any(o.is_set() for o in group):
                    if ((abort_signal is not None and abort_signal.is_set())
                            or (abort_check is not None and abort_check())):
                        raise AbortedError('User aborted during provider admission')
                    remaining = deadline - time.monotonic()
                    if remaining <= 0:
                        return False
                    _note_dispatch_wait()
                    _notify_wait_tick(wait_tick, wait_cause, '[Dispatch]')
                    wake.wait(remaining if abort_check is None
                              else min(remaining, ABORT_POLL_INTERVAL_S))
        return True
    finally:
        state.record_queue_wait(started)


async def _await_gate_openings_async(openings, seconds, *, state, abort_check,
                                     wait_tick=None, wait_cause='',
                                     abort_signal=None, any_open=False) -> bool:
    from lib.llm import AbortedError
    from lib.llm._transport import ABORT_POLL_INTERVAL_S
    started = time.monotonic()
    deadline = started + seconds
    stop = abort_signal.subscribe_async() if abort_signal is not None else None
    try:
        for group in ((openings,) if any_open else ((o,) for o in openings)):
            with ExitStack() as subs:
                changes = tuple(o.subscribe_async() for o in group)
                for ch in changes:
                    subs.callback(ch.close)
                changed = tuple(ch.future for ch in changes)
                wakes = (*changed, stop.future) if stop else changed
                while not any(f.done() for f in changed):
                    if (stop and stop.future.done()) or (abort_check is not None and abort_check()):
                        raise AbortedError('User aborted during provider admission')
                    remaining = deadline - time.monotonic()
                    if remaining <= 0:
                        return False
                    _note_dispatch_wait()
                    _notify_wait_tick(wait_tick, wait_cause, '[Dispatch]')
                    await asyncio.wait(
                        wakes, return_when=asyncio.FIRST_COMPLETED,
                        timeout=(remaining if abort_check is None
                                 else min(remaining, ABORT_POLL_INTERVAL_S)))
        return True
    finally:
        if stop is not None:
            stop.close()
        state.record_queue_wait(started)


def _wait_for_shared_contention_admission(
        dispatcher, slot, sleep_fn, log_prefix, *, state, abort_check, wait_tick=None) -> None:
    started, gates, opened, announced = time.monotonic(), [], False, False
    model = str(getattr(slot, 'model', '') or '')
    prov = str(getattr(slot, 'routing_provider_id', '') or getattr(slot, 'provider_id', '') or '')
    while True:
        try:
            delay_s, admitted, openings, decision_gates, wait_s = _shared_contention_admission_decision(dispatcher, slot)
        except Exception as exc:
            logger.debug('%s shared-contention admission failed: %s', log_prefix, exc)
            sleep_fn(_DEFAULT_429_RETRY_DELAY_S)
            return
        if gates and not decision_gates:
            opened = True
        gates.extend(g for g in decision_gates if g not in gates)
        if delay_s > 0:
            block_s = wait_s if wait_s > 0 else delay_s
            with _provider_wait_scope(state, wait_s, cause='quota', announce=not announced,
                                      model=model, provider=prov):
                _notify_wait_tick(wait_tick, 'quota', log_prefix)
                if openings:
                    opened = _await_gate_openings(
                        openings, block_s, state=state, abort_check=abort_check,
                        wait_tick=wait_tick, wait_cause='quota')
                else:
                    _note_dispatch_wait()
                    sleep_fn(delay_s)
            announced = True
        if opened or admitted:
            break
    _log_admission_wait(log_prefix, started, gates, opened, state=state)


async def _wait_for_shared_contention_admission_async(
        dispatcher, slot, *, state, abort_check, async_sleep_fn,
        log_prefix, wait_tick=None) -> None:
    started, gates, opened, announced = time.monotonic(), [], False, False
    model = str(getattr(slot, 'model', '') or '')
    prov = str(getattr(slot, 'routing_provider_id', '') or getattr(slot, 'provider_id', '') or '')
    while True:
        try:
            delay_s, admitted, openings, decision_gates, wait_s = _shared_contention_admission_decision(dispatcher, slot)
        except Exception as exc:
            logger.debug('%s shared-contention admission failed: %s', log_prefix, exc)
            w0 = time.monotonic()
            await async_sleep_fn(_DEFAULT_429_RETRY_DELAY_S, abort_check)
            state.record_queue_wait(w0)
            return
        if gates and not decision_gates:
            opened = True
        gates.extend(g for g in decision_gates if g not in gates)
        if delay_s > 0:
            block_s = wait_s if wait_s > 0 else delay_s
            with _provider_wait_scope(state, wait_s, cause='quota', announce=not announced,
                                      model=model, provider=prov):
                _notify_wait_tick(wait_tick, 'quota', log_prefix)
                if openings:
                    opened = await _await_gate_openings_async(
                        openings, block_s, state=state, abort_check=abort_check,
                        wait_tick=wait_tick, wait_cause='quota')
                else:
                    _note_dispatch_wait()
                    w0 = time.monotonic()
                    await async_sleep_fn(delay_s, abort_check)
                    state.record_queue_wait(w0)
            announced = True
        if opened or admitted:
            break
    _log_admission_wait(log_prefix, started, gates, opened, state=state)


def _join_paced_send(dispatcher, slot, state):
    lane_of = getattr(dispatcher, 'pacing_lane', None)
    if not callable(lane_of):
        return None
    from lib.http_transport.provider_pacing import shared_pacer
    from lib.llm_dispatch import quota_watch
    ticket = shared_pacer().join(
        lane_of(slot), window_s=quota_watch.WINDOW_S,
        order=getattr(state, 'pacing_order', None))
    state.pacing_order = ticket.order
    state.pacing_ticket = ticket
    return ticket


def _pace_send_now(dispatcher, slot, state) -> None:
    ticket = _join_paced_send(dispatcher, slot, state)
    if ticket is None:
        return
    delay_s, _ = ticket.poll()
    if delay_s > 0:
        ticket.cancel()
        state.pacing_ticket = None
        from lib.llm_dispatch._api_errors import DispatchSharedContentionDeferred
        raise DispatchSharedContentionDeferred(retry_after_s=delay_s)


def _log_paced_wait(log_prefix, ticket, started, *, state) -> None:
    provider, credential, model = ticket.lane
    log = logger.debug if getattr(state, 'holding_app_minute_limit', False) else logger.info
    log('%s [Dispatch] paced send waited %.2fs for the provider window on %s/%s:%s',
        log_prefix, time.monotonic() - started, provider, credential, model)


def _wait_for_paced_send(ticket, *, state, abort_check, log_prefix, wait_tick=None) -> None:
    started, waited, announced = time.monotonic(), False, False
    try:
        while True:
            delay_s, changed = ticket.poll()
            if delay_s <= 0:
                break
            waited = True
            cause = ticket.wait_cause()
            with _provider_wait_scope(state, ticket.provider_hold_remaining(), cause=cause,
                                      announce=not announced, model=str(ticket.lane[2] or ''),
                                      provider=str(ticket.lane[0] or '')):
                _await_gate_openings((changed,), delay_s, state=state, abort_check=abort_check,
                                     wait_tick=wait_tick, wait_cause=cause)
            announced = True
    except BaseException:
        ticket.cancel()
        raise
    if waited:
        _log_paced_wait(log_prefix, ticket, started, state=state)


async def _wait_for_paced_send_async(ticket, *, state, abort_check, log_prefix, wait_tick=None) -> None:
    started, waited, announced = time.monotonic(), False, False
    try:
        while True:
            delay_s, changed = ticket.poll()
            if delay_s <= 0:
                break
            waited = True
            cause = ticket.wait_cause()
            with _provider_wait_scope(state, ticket.provider_hold_remaining(), cause=cause,
                                      announce=not announced, model=str(ticket.lane[2] or ''),
                                      provider=str(ticket.lane[0] or '')):
                await _await_gate_openings_async((changed,), delay_s, state=state,
                                                 abort_check=abort_check, wait_tick=wait_tick,
                                                 wait_cause=cause)
            announced = True
    except BaseException:
        ticket.cancel()
        raise
    if waited:
        _log_paced_wait(log_prefix, ticket, started, state=state)


def _paced_call(state, call, *args, **kwargs):
    from lib.http_transport.provider_pacing import paced_send
    with paced_send(getattr(state, 'pacing_ticket', None)):
        return call(*args, **kwargs)


async def _paced_acall(state, call, *args, **kwargs):
    from lib.http_transport.provider_pacing import paced_send
    with paced_send(getattr(state, 'pacing_ticket', None)):
        return await call(*args, **kwargs)


def _note_paced_send_refused(state, error) -> None:
    ticket = getattr(state, 'pacing_ticket', None)
    if ticket is None:
        return
    from lib.llm.llm_errors import is_subscription_quota_error
    state.pacing_ticket = None
    msg = str(error)
    plan = _bridge.call('contention_plan_paced_refusal', {
        'error_message': msg,
        'is_subscription_quota': bool(getattr(error, 'is_subscription_quota', False)),
        'is_subscription_quota_text': bool(is_subscription_quota_error(msg)),
    })
    signals = getattr(error, 'provider_rate_signals', None)
    if plan['strip_account_hold'] and signals is not None:
        signals = replace(signals, retry_after_s=None, remaining=None, reset_s=None)
    ticket.rejected(signals, request_limit=bool(plan['request_limit']))


def _note_paced_send_answered(state) -> None:
    ticket = getattr(state, 'pacing_ticket', None)
    if ticket is not None:
        state.pacing_ticket = None
        ticket.accepted()


def _note_shared_contention_recovered(dispatcher, slot, log_prefix, *, admitted_at: float) -> None:
    note_success = getattr(dispatcher, 'note_shared_success', None)
    if not callable(note_success):
        return
    try:
        note_success(slot, admitted_at=admitted_at)
    except Exception as exc:
        logger.debug('%s note_shared_success failed: %s', log_prefix, exc)
