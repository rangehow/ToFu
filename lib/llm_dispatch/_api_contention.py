"""Shared-key contention admission, backoff and recovery accounting.

After the shared-contention gate, every attempt waits for its turn in the
provider pacing queue of its slot's quota lane (``LLMDispatcher.pacing_lane``,
``lib.http_transport.provider_pacing``; docs/NETWORK.md "Provider pacing").
"""

import asyncio
from contextlib import ExitStack, contextmanager, nullcontext
from dataclasses import replace
import math
import time
from lib.log import get_logger
from lib.llm.diagnostic_timing import timed_stage

logger = get_logger('lib.llm_dispatch.api')


_DEFAULT_429_RETRY_DELAY_S = 0.3


def _shared_contention_retry_delay(dispatcher, slot, is_contention,
                                   log_prefix, *,
                                   per_credential: bool = False,
                                   retry_after_s: float | None = None) -> float:
    """Arm the rejected gate, retaining legacy delay for old dispatchers.

    ``per_credential`` marks a limit of the slot's own credential (a gateway
    AppId's minute limit) rather than one every credential shares.
    ``retry_after_s`` is the hold the provider named for this rejection.
    """
    if not is_contention:
        return _DEFAULT_429_RETRY_DELAY_S
    note_contention = getattr(dispatcher, 'note_shared_contention', None)
    if not callable(note_contention):
        return _DEFAULT_429_RETRY_DELAY_S
    try:
        retry_delay = float(note_contention(
            slot, per_credential=per_credential, retry_after_s=retry_after_s))
        # Current dispatchers apply the delay before the next network request,
        # where every task sees the same gate. Older/fake dispatchers
        # have no admission hook, so preserve their post-failure delay.
        if callable(getattr(
                dispatcher, 'reserve_shared_contention_probe', None)):
            return 0.0
        if math.isfinite(retry_delay) and retry_delay >= 0:
            return max(_DEFAULT_429_RETRY_DELAY_S, retry_delay)
    except Exception as exc:
        logger.debug('%s note_shared_contention failed: %s', log_prefix, exc)
    return _DEFAULT_429_RETRY_DELAY_S


def _shared_contention_admission_decision(dispatcher, slot):
    """Return ``(delay_s, admitted, openings, gates, wait_s)``.

    ``openings`` are the armed gates' signals; decisions of dispatchers
    without them only ever wait out ``delay_s``. ``wait_s`` is the
    provider-named hold still in force (0 for this process's own backoff).
    """
    reserve_probe = getattr(
        dispatcher, 'reserve_shared_contention_probe', None)
    if not callable(reserve_probe):
        return 0.0, True, (), (), 0.0
    decision = reserve_probe(slot)
    delay_s = float(decision.delay_s)
    admitted = bool(decision.admitted)
    wait_s = float(getattr(decision, 'wait_s', 0.0) or 0.0)
    if not math.isfinite(delay_s) or delay_s < 0:
        raise ValueError(f'invalid shared-contention delay: {delay_s!r}')
    if not math.isfinite(wait_s) or wait_s < 0:
        raise ValueError(f'invalid provider wait: {wait_s!r}')
    return (delay_s, admitted, tuple(getattr(decision, 'openings', ())),
            tuple(getattr(decision, 'gates', ())), wait_s)


def _shared_contention_immediate_admission(
        dispatcher, slot, log_prefix) -> float | None:
    """Return 0 when reserved now, a positive defer delay, or None to wait.

    ``None`` preserves compatibility with old/fake dispatchers and turns a
    coordinator defect into the ordinary waitable path. A positive result is
    read-only: the family probe clock is not advanced when optional work
    yields.
    """
    reserve_now = getattr(
        dispatcher, 'reserve_shared_contention_probe_now', None)
    if not callable(reserve_now):
        return None
    try:
        decision = reserve_now(slot)
        delay_s = float(decision.delay_s)
        admitted = bool(decision.admitted)
        if not math.isfinite(delay_s) or delay_s < 0:
            raise ValueError(
                f'invalid immediate shared-contention delay: {delay_s!r}')
        if admitted:
            if delay_s > 0:
                raise ValueError(
                    'immediate shared-contention admission cannot wait')
            return 0.0
        if delay_s <= 0:
            raise ValueError(
                'deferred shared-contention admission needs a positive delay')
        return delay_s
    except Exception as exc:
        logger.debug('%s immediate shared-contention admission failed: %s',
                     log_prefix, exc)
        return None


def _notify_wait_tick(wait_tick, cause: str, log_prefix: str) -> None:
    """Report one slice of a long pre-transport wait; never break dispatch."""
    if wait_tick is None:
        return
    try:
        wait_tick(cause)
    except Exception as exc:
        logger.debug('%s wait tick raised: %s', log_prefix, exc)


def _note_dispatch_wait() -> None:
    """Beat the invocation's dispatch clock while this wait loop is running.

    The dispatch owner is the only component that knows a pre-transport wait is
    live; refreshing the task's existing liveness clock here keeps a cooling
    slot or a paginated gate wait from looking like a wedged worker. A loop
    that actually wedges stops calling this, so the reaper keeps its job.
    """
    try:
        from lib.tasks_pkg.provider_wait import note_dispatch_wait
        note_dispatch_wait()
    except Exception as exc:
        logger.debug('[Dispatch] task wait heartbeat unavailable: %s', exc)


def _provider_wait_scope(state, seconds, *, cause: str,
                         announce: bool = True, model: str = '',
                         provider: str = ''):
    """Publish one provider-named hold as a first-class task wait.

    The marker (``tasks_pkg.provider_wait``) is what lets the reaper tell a
    multi-hour quota window from a wedged worker; the wait site's own
    ``wait_tick`` keeps the ordinary heartbeat fresh as a second witness.
    Dispatchers without a task publisher (and waits this process itself
    paced) get a no-op scope.
    """
    factory = getattr(state, 'provider_wait_scope', None)
    if not callable(factory):
        # The invocation binds its task once (tasks_pkg.task_scope), so direct
        # dispatch callers (research/paper engines, non-stream chat, fallback)
        # publish their wait without carrying a task-scoped publisher.
        factory = _current_task_publisher()
    try:
        seconds = float(seconds or 0.0)
    except (TypeError, ValueError):
        seconds = 0.0
    if not callable(factory) or not math.isfinite(seconds) or seconds <= 0:
        return nullcontext()
    try:
        cause_fields = getattr(state, 'provider_wait_cause', None)
        cause_fields = dict(cause_fields) if isinstance(cause_fields, dict) else {}
        if model:
            cause_fields['model'] = model
        if provider:
            cause_fields['provider'] = provider
        scope = factory(
            seconds,
            reason=cause_fields.get('reason') or cause or 'provider_window',
            cause=cause_fields or None,
            announce=announce,
        )
    except Exception as exc:
        logger.debug('[Dispatch] provider wait publisher failed: %s', exc)
        return nullcontext()

    @contextmanager
    def _published():
        # The per-slice wait tick reads this same deadline, so its HUD frame
        # cannot replace the provider reset with a generic "waiting" label.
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
    seconds = wait.sleep_seconds
    if wait.reset_at is not None:
        seconds = min(seconds, max(0.0, wait.reset_at - time.time()))
    if not seconds:
        yield 0.0
        return
    previous = state.provider_wait_cause
    state.provider_wait_cause = {
        'model': wait.model, 'provider': wait.provider, 'reason': wait.reason,
        # A named reset is honored even if an unobservable top-up is earlier.
        'action': '' if wait.provider_named else wait.action,
        'provider_named': wait.provider_named, 'dispatch_recovery': True,
        'provider_reset_at': wait.reset_at,
    }
    signature = (wait.model, wait.provider, wait.reason, wait.reset_at)
    try:
        with _provider_wait_scope(state, seconds, cause=wait.reason,
                                  announce=signature != state.quota.announced):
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
                                             abort_check=abort_check, abort_signal=state.quota.abort_signal,
                                             any_open=True)


def _current_task_publisher():
    try:
        from lib.tasks_pkg.provider_wait import current_provider_wait_scope
        return current_provider_wait_scope()
    except Exception as exc:
        logger.debug('[Dispatch] task wait publisher unavailable: %s', exc)
        return None


def _current_provider_hold(state, dispatcher, capability, *, exclude_models=None,
                          exclude_keys=None, exclude_pairs=None, prefer_model=None):
    """The provider-named hold this dispatch is waiting on, or ``None``.

    Prefers this request's own rejection (its cause carries the recharge hint),
    then the earliest provider-named reset among capable cooling slots. A slot
    parked by another request's 429 is the same account window and is equally
    ours to wait on.
    """
    now = time.time()
    try:
        until = float(getattr(state, 'provider_retry_at', 0.0) or 0.0)
    except (TypeError, ValueError):
        until = 0.0
    if math.isfinite(until) and until > now:
        cause = getattr(state, 'provider_wait_cause', None) or {}
        return {
            'until': until,
            'providerNamed': True,
            'reason': str(cause.get('reason') or 'quota'),
            'model': str(cause.get('model') or ''),
            'provider': str(cause.get('provider') or ''),
            'action': str(cause.get('action') or ''),
            'action_hint': str(cause.get('action_hint') or ''),
        }
    read = getattr(dispatcher, 'provider_hold', None)
    if not callable(read):
        return None
    try:
        return read(capability, exclude_models=exclude_models,
                    exclude_keys=exclude_keys, exclude_pairs=exclude_pairs,
                    prefer_model=prefer_model)
    except Exception as exc:
        logger.debug('[Dispatch] provider hold read failed: %s', exc)
        return None


@contextmanager
def _provider_hold_scope(state, hold, *, announce=True):
    """Publish a provider-named hold for one cooling-slot wait slice."""
    try:
        seconds = float((hold or {}).get('until') or 0.0) - time.time()
    except (AttributeError, TypeError, ValueError):
        seconds = 0.0
    if not isinstance(hold, dict) or not hold.get('providerNamed') or seconds <= 0:
        _note_dispatch_wait()
        yield False
        return
    cause = {
        'reason': str(hold.get('reason') or 'quota'),
        'model': str(hold.get('model') or ''),
        'provider': str(hold.get('provider') or ''),
        'action': str(hold.get('action') or ''),
        'action_hint': str(hold.get('action_hint') or ''),
    }
    previous = getattr(state, 'provider_wait_cause', None)
    state.provider_wait_cause = cause
    try:
        from lib.tasks_pkg.provider_wait import wait_will_announce
        announced = bool(announce and wait_will_announce(seconds))
        with _provider_wait_scope(
                state, seconds, cause=cause['reason'], announce=announce,
                model=cause['model'], provider=cause['provider']):
            yield announced
    finally:
        state.provider_wait_cause = previous


def _admit_or_defer_shared_contention(
        dispatcher, slot, sleep_fn, log_prefix, *, defer: bool,
        state, abort_check, wait_tick=None) -> float:
    """Use ordinary wait admission or yield optional work before transport.

    Returns the monotonic instant the request was cleared to send; its
    success opens only gates that last rejected before then. ``wait_tick``
    receives the wait cause on every slice so a long provider hold stays a
    live, visible wait instead of a silent one the reaper must kill.
    """
    if defer:
        delay_s = _shared_contention_immediate_admission(
            dispatcher, slot, log_prefix)
        if delay_s is not None:
            if delay_s > 0:
                from lib.llm_dispatch._api_errors import (
                    DispatchSharedContentionDeferred,
                )
                raise DispatchSharedContentionDeferred(
                    retry_after_s=delay_s)
            _pace_send_now(dispatcher, slot, state)
            return time.monotonic()
    _wait_for_shared_contention_admission(
        dispatcher, slot, sleep_fn, log_prefix,
        state=state, abort_check=abort_check, wait_tick=wait_tick)
    ticket = _join_paced_send(dispatcher, slot, state)
    if ticket is not None:
        _wait_for_paced_send(ticket, state=state, abort_check=abort_check,
                             log_prefix=log_prefix, wait_tick=wait_tick)
    return time.monotonic()


def _log_admission_wait(log_prefix, started, gates, opened, *, state) -> None:
    """Record waits; repeated same-model minute-limit probes use DEBUG."""
    if not gates:
        return
    log = logger.debug if getattr(state, 'holding_app_minute_limit', False) else logger.info
    log('%s [Dispatch] shared-contention admission wait %.2fs on %s '
                '(%s)', log_prefix, time.monotonic() - started,
                ', '.join(f'{provider}/{credential or "*"}:{model}'
                          for provider, credential, model in gates),
                'gate opened' if opened else 'probe due')


@timed_stage('dispatcher_wait')
def _await_gate_openings(openings, seconds, *, state, abort_check,
                         wait_tick=None, wait_cause='', abort_signal=None, any_open=False) -> bool:
    """Wait for a gate group; alternatives wake on any, serial gates on all.

    Abortable like ``abortable_sleep``; the whole wait is dispatcher
    backpressure in ``state``'s queue-wait accounting. Each poll slice
    reports ``wait_tick(wait_cause)`` so a provider-named multi-hour hold
    stays live and visible instead of silently starving the task.
    """
    from lib.llm import AbortedError
    from lib.llm._transport import ABORT_POLL_INTERVAL_S
    started = time.monotonic()
    deadline = started + seconds
    try:
        for group in ((openings,) if any_open else ((opening,) for opening in openings)):
            with _cancellable_opening(group, abort_signal) as wake:
                while not any(opening.is_set() for opening in group):
                    if (abort_signal is not None and abort_signal.is_set()
                            or abort_check is not None and abort_check()):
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


@contextmanager
def _cancellable_opening(group, abort_signal):
    if len(group) == 1 and abort_signal is None:
        yield group[0]
        return
    import threading
    wake = threading.Event()
    with ExitStack() as subscriptions:
        for signal in group:
            subscriptions.callback(signal.subscribe_event(wake).close)
        if abort_signal is not None:
            subscriptions.callback(abort_signal.subscribe_event(wake).close)
        yield wake


async def _await_gate_openings_async(openings, seconds, *, state,
                                     abort_check, wait_tick=None,
                                     wait_cause='', abort_signal=None, any_open=False) -> bool:
    """Async counterpart to :func:`_await_gate_openings`."""
    from lib.llm import AbortedError
    from lib.llm._transport import ABORT_POLL_INTERVAL_S
    started = time.monotonic()
    deadline = started + seconds
    stop = abort_signal.subscribe_async() if abort_signal is not None else None
    try:
        for group in ((openings,) if any_open else ((opening,) for opening in openings)):
            with ExitStack() as subscriptions:
                changes = tuple(opening.subscribe_async() for opening in group)
                for change in changes:
                    subscriptions.callback(change.close)
                changed = tuple(change.future for change in changes)
                wakes = (*changed, stop.future) if stop else changed
                while not any(future.done() for future in changed):
                    if (stop and stop.future.done() or abort_check is not None and abort_check()):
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
        dispatcher, slot, sleep_fn, log_prefix, *, state,
        abort_check, wait_tick=None) -> None:
    """Synchronously wait for one pre-request family probe reservation.

    An armed gate is awaited through its openings, so the gate opening
    releases this request at once instead of at its reserved slot.
    ``sleep_fn`` waits out decisions that carry no openings.
    """
    started = time.monotonic()
    gates = []
    opened = False
    announced = False
    while True:
        try:
            delay_s, admitted, openings, decision_gates, wait_s = \
                _shared_contention_admission_decision(dispatcher, slot)
        except Exception as exc:
            # Fail closed to the historical 0.3s retry rather than turning a
            # coordinator defect into an unbounded upstream request herd.
            logger.debug('%s shared-contention admission failed: %s',
                         log_prefix, exc)
            sleep_fn(_DEFAULT_429_RETRY_DELAY_S)
            return
        if gates and not decision_gates:
            opened = True  # the gate opened between two decisions
        gates.extend(gate for gate in decision_gates if gate not in gates)
        if delay_s > 0:
            # A provider-named hold may outlast the reaper's silence window;
            # publish it and block on the gate's own opening signal for the
            # whole hold instead of re-deriving it from short slices.
            block_s = wait_s if wait_s > 0 else delay_s
            with _provider_wait_scope(
                    state, wait_s, cause='quota', announce=not announced,
                    model=str(getattr(slot, 'model', '') or ''),
                    provider=str(getattr(slot, 'routing_provider_id', '')
                                 or getattr(slot, 'provider_id', '') or '')):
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
    """Asynchronously wait for one pre-request family probe reservation."""
    started = time.monotonic()
    gates = []
    opened = False
    announced = False
    while True:
        try:
            delay_s, admitted, openings, decision_gates, wait_s = \
                _shared_contention_admission_decision(dispatcher, slot)
        except Exception as exc:
            logger.debug('%s shared-contention admission failed: %s',
                         log_prefix, exc)
            wait_started = time.monotonic()
            await async_sleep_fn(_DEFAULT_429_RETRY_DELAY_S, abort_check)
            state.record_queue_wait(wait_started)
            return
        if gates and not decision_gates:
            opened = True  # the gate opened between two decisions
        gates.extend(gate for gate in decision_gates if gate not in gates)
        if delay_s > 0:
            block_s = wait_s if wait_s > 0 else delay_s
            with _provider_wait_scope(
                    state, wait_s, cause='quota', announce=not announced,
                    model=str(getattr(slot, 'model', '') or ''),
                    provider=str(getattr(slot, 'routing_provider_id', '')
                                 or getattr(slot, 'provider_id', '') or '')):
                _notify_wait_tick(wait_tick, 'quota', log_prefix)
                if openings:
                    opened = await _await_gate_openings_async(
                        openings, block_s, state=state, abort_check=abort_check,
                        wait_tick=wait_tick, wait_cause='quota')
                else:
                    _note_dispatch_wait()
                    wait_started = time.monotonic()
                    await async_sleep_fn(delay_s, abort_check)
                    state.record_queue_wait(wait_started)
            announced = True
        if opened or admitted:
            break
    _log_admission_wait(log_prefix, started, gates, opened, state=state)


async def _admit_or_defer_shared_contention_async(
        dispatcher, slot, *, state, abort_check, async_sleep_fn,
        log_prefix, defer: bool, wait_tick=None) -> float:
    """Async counterpart of :func:`_admit_or_defer_shared_contention`."""
    if defer:
        delay_s = _shared_contention_immediate_admission(
            dispatcher, slot, log_prefix)
        if delay_s is not None:
            if delay_s > 0:
                from lib.llm_dispatch._api_errors import (
                    DispatchSharedContentionDeferred,
                )
                raise DispatchSharedContentionDeferred(
                    retry_after_s=delay_s)
            _pace_send_now(dispatcher, slot, state)
            return time.monotonic()
    await _wait_for_shared_contention_admission_async(
        dispatcher,
        slot,
        state=state,
        abort_check=abort_check,
        async_sleep_fn=async_sleep_fn,
        log_prefix=log_prefix,
        wait_tick=wait_tick,
    )
    ticket = _join_paced_send(dispatcher, slot, state)
    if ticket is not None:
        await _wait_for_paced_send_async(
            ticket, state=state, abort_check=abort_check,
            log_prefix=log_prefix, wait_tick=wait_tick)
    return time.monotonic()


def _join_paced_send(dispatcher, slot, state):
    """Queue this attempt in its quota lane's provider pacing.

    The lane's window is the provider's limit window (``quota_watch.WINDOW_S``,
    the gateway's minute); a window the provider names in its headers
    replaces it. Dispatchers without ``pacing_lane`` (old/fake) do not pace.
    Every later attempt of the request, on any lane, keeps the turn of its
    first ticket.
    """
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
    """Immediate-only pacing: send now or yield with the lane's delay."""
    ticket = _join_paced_send(dispatcher, slot, state)
    if ticket is None:
        return
    delay_s, _changed = ticket.poll()
    if delay_s > 0:
        ticket.cancel()
        state.pacing_ticket = None
        from lib.llm_dispatch._api_errors import (
            DispatchSharedContentionDeferred,
        )
        raise DispatchSharedContentionDeferred(retry_after_s=delay_s)


def _log_paced_wait(log_prefix, ticket, started, *, state) -> None:
    provider, credential, model = ticket.lane
    log = logger.debug if getattr(state, 'holding_app_minute_limit', False) else logger.info
    log('%s [Dispatch] paced send waited %.2fs for the provider window '
                'on %s/%s:%s', log_prefix, time.monotonic() - started,
                provider, credential, model)


def _wait_for_paced_send(ticket, *, state, abort_check, log_prefix,
                         wait_tick=None) -> None:
    """Wait, abortably and metered as queue wait, until the lane grants it."""
    started = time.monotonic()
    waited = False
    announced = False
    try:
        while True:
            delay_s, changed = ticket.poll()
            if delay_s <= 0:
                break
            waited = True
            cause = ticket.wait_cause()
            with _provider_wait_scope(
                    state, ticket.provider_hold_remaining(), cause=cause,
                    announce=not announced,
                    model=str(ticket.lane[2] or ''),
                    provider=str(ticket.lane[0] or '')):
                _await_gate_openings(
                    (changed,), delay_s, state=state, abort_check=abort_check,
                    wait_tick=wait_tick, wait_cause=cause)
            announced = True
    except BaseException:
        ticket.cancel()
        raise
    if waited:
        _log_paced_wait(log_prefix, ticket, started, state=state)


async def _wait_for_paced_send_async(ticket, *, state, abort_check,
                                     log_prefix, wait_tick=None) -> None:
    """Async :func:`_wait_for_paced_send`: a lane change wakes this loop."""
    started = time.monotonic()
    waited = False
    announced = False
    try:
        while True:
            delay_s, changed = ticket.poll()
            if delay_s <= 0:
                break
            waited = True
            cause = ticket.wait_cause()
            with _provider_wait_scope(
                    state, ticket.provider_hold_remaining(), cause=cause,
                    announce=not announced,
                    model=str(ticket.lane[2] or ''),
                    provider=str(ticket.lane[0] or '')):
                await _await_gate_openings_async(
                    (changed,), delay_s, state=state, abort_check=abort_check,
                    wait_tick=wait_tick, wait_cause=cause)
            announced = True
    except BaseException:
        ticket.cancel()
        raise
    if waited:
        _log_paced_wait(log_prefix, ticket, started, state=state)


def _paced_call(state, call, *args, **kwargs):
    """Run one transport call with its sends bound to the attempt's ticket.

    The managed transports then stamp when the request is actually written
    (``provider_pacing.note_wire_send``).
    """
    from lib.http_transport.provider_pacing import paced_send
    with paced_send(getattr(state, 'pacing_ticket', None)):
        return call(*args, **kwargs)


async def _paced_acall(state, call, *args, **kwargs):
    """Async :func:`_paced_call`; the binding stays in this task."""
    from lib.http_transport.provider_pacing import paced_send
    with paced_send(getattr(state, 'pacing_ticket', None)):
        return await call(*args, **kwargs)


def _note_paced_send_refused(state, error) -> None:
    """The provider refused the attempt's send: its lane learns from it.

    A gateway per-minute request-limit body names a request-count limit over
    the lane's window; ``provider_rate_signals`` carries the response's
    ``Retry-After`` and rate-limit headers.

    A subscription-quota reset is an ACCOUNT hold, not this lane's send
    admission. Applying its multi-hour ``Retry-After`` here parked every
    later attempt behind a silent pacer wait even after the owner topped the
    account up; the slot/account cooldown already owns that wait, so keep
    only the lane's request-limit evidence.
    """
    ticket = getattr(state, 'pacing_ticket', None)
    if ticket is None:
        return
    from lib.llm.llm_errors import is_subscription_quota_error
    from lib.llm_dispatch.quota_watch import minute_limit
    state.pacing_ticket = None
    signals = getattr(error, 'provider_rate_signals', None)
    if (getattr(error, 'is_subscription_quota', False)
            or is_subscription_quota_error(str(error))):
        signals = (replace(signals, retry_after_s=None, remaining=None, reset_s=None)
                   if signals is not None else None)
    ticket.rejected(signals,
                    request_limit=minute_limit(str(error)) == 'rpm')


def _note_paced_send_answered(state) -> None:
    """The provider served the attempt's send."""
    ticket = getattr(state, 'pacing_ticket', None)
    if ticket is not None:
        state.pacing_ticket = None
        ticket.accepted()


def _note_shared_contention_recovered(dispatcher, slot, log_prefix, *,
                                      admitted_at: float) -> None:
    """Best-effort signal that a request cleared to send at ``admitted_at``
    (monotonic) succeeded: gates that last rejected before it open."""
    note_success = getattr(dispatcher, 'note_shared_success', None)
    if not callable(note_success):
        return
    try:
        note_success(slot, admitted_at=admitted_at)
    except Exception as exc:
        logger.debug('%s note_shared_success failed: %s', log_prefix, exc)
