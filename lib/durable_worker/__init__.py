"""Synchronous durable-worker runner with injected execution and storage ports."""

from __future__ import annotations

from collections.abc import Callable, Iterable, Mapping
from contextlib import contextmanager
from dataclasses import dataclass, field
import threading, time
from typing import Any, Literal, Protocol
from uuid import uuid4

from lib.error_envelope import _rust_bridge as _bridge
from lib.identity import PrincipalContext
from lib.log import get_logger
from lib.observability import TaskStartupIntervals
from lib.storage.generated_worker_job_contract import WorkerTerminalStatus
from lib.storage.retry import is_transient_storage_error

logger = get_logger(__name__)
_call = _bridge.call

WorkerRunState = Literal["idle", "succeeded", "failed", "cancelled", "lease_lost", "protocol_error",
                         "terminal_unconfirmed", "suspended", "suspension_unconfirmed", "settlement_unconfirmed"]

class WorkerConfigurationError(RuntimeError): pass
class WorkerProtocolError(RuntimeError): pass
class WorkerLeaseLost(RuntimeError): pass
class WorkerCancellationRequested(RuntimeError): pass
class WorkerDomainSettlementUnknown(RuntimeError): pass

for _cls in (WorkerConfigurationError, WorkerProtocolError, WorkerLeaseLost,
             WorkerCancellationRequested, WorkerDomainSettlementUnknown):
    _bridge.register_error_type(_cls.__name__, lambda _r, msg, c=_cls: c(msg))


@dataclass(frozen=True, slots=True)
class WorkerKindSafety:
    durable_event_replay: bool = False
    terminal_accounting_settlement: bool = False
    cooperative_cancellation: bool = False
    externally_visible_side_effect_fencing: bool = False

    def _as_dict(self): return {k: getattr(self, k) for k in self.__slots__}
    def __post_init__(self) -> None: _call('dw_validate_kind_safety', self._as_dict(), strict=False)
    blockers = property(lambda self: tuple(_call('dw_kind_safety_blockers', self._as_dict())['blockers']))
    production_ready = property(lambda self: not self.blockers)


@dataclass(frozen=True, slots=True)
class WorkerJobOutcome:
    status: WorkerTerminalStatus
    result_ref: str = ""
    error: Mapping[str, Any] = field(default_factory=dict)
    replay_cursor: int = 0

    def __post_init__(self) -> None:
        _call('dw_validate_job_outcome', {'status': self.status, 'result_ref': self.result_ref,
              'error_is_mapping': isinstance(self.error, Mapping), 'replay_cursor': self.replay_cursor}, strict=False)


@dataclass(frozen=True, slots=True)
class WorkerJobSuspension:
    available_at_ms: int
    replay_cursor: int = 0
    acknowledged_cancel_sequence: int = 0

    def __post_init__(self) -> None:
        _call('dw_validate_job_suspension', {'available_at_ms': self.available_at_ms, 'replay_cursor': self.replay_cursor,
              'acknowledged_cancel_sequence': self.acknowledged_cancel_sequence}, strict=False)


@dataclass(frozen=True, slots=True)
class WorkerJobClaim:
    task_id: str
    task_kind: str
    worker_id: str
    fencing_token: int
    lease_deadline_ms: int
    payload: Mapping[str, Any]
    principal: PrincipalContext
    replay_cursor: int
    cancel_sequence: int
    cancel_reason: str
    wake_sequence: int = 0

    @classmethod
    def from_document(cls, document: Mapping[str, Any], *, expected_worker_id: str) -> 'WorkerJobClaim':
        doc = dict(document) if isinstance(document, Mapping) else None
        raw_p = (doc.get('payload') or {}).get('principal') if isinstance(doc and doc.get('payload'), Mapping) else None
        parsed = _call('dw_parse_job_claim', {'document': doc, 'expected_worker_id': expected_worker_id,
                       'principal_scopes_non_list': isinstance(raw_p, Mapping) and isinstance(raw_p.get('scopes'), (tuple, set, frozenset))}, strict=False)
        return cls(**{k: v for k, v in parsed.items() if k != 'principal'},
                   payload=dict(document['payload']), principal=PrincipalContext.from_payload(parsed['principal']))


@dataclass(slots=True)
class WorkerExecutionContext:
    claim: WorkerJobClaim
    shutdown_event: threading.Event | None = field(default=None, repr=False)
    startup: TaskStartupIntervals = field(default_factory=TaskStartupIntervals, repr=False)
    _authority_lost: threading.Event = field(default_factory=threading.Event, init=False, repr=False)
    _cancel_requested: threading.Event = field(default_factory=threading.Event, init=False, repr=False)
    _state_lock: threading.Lock = field(default_factory=threading.Lock, init=False, repr=False)
    _replay_cursor: int = field(default=0, init=False, repr=False)
    _cancel_reason: str = field(default="", init=False, repr=False)
    _cancel_sequence: int = field(default=0, init=False, repr=False)

    def __post_init__(self) -> None:
        self._replay_cursor, self._cancel_reason, self._cancel_sequence = (
            self.claim.replay_cursor, self.claim.cancel_reason, self.claim.cancel_sequence)
        if self.claim.cancel_sequence > 0:
            self._cancel_requested.set()

    def _locked(self, attr):
        with self._state_lock: return getattr(self, attr)

    principal = property(lambda self: self.claim.principal)
    fencing_token = property(lambda self: self.claim.fencing_token)
    authority_lost = property(lambda self: self._authority_lost.is_set() or (self.shutdown_event is not None and self.shutdown_event.is_set()))
    cancellation_requested = property(lambda self: self._cancel_requested.is_set())
    cancellation_reason = property(lambda self: self._locked('_cancel_reason'))
    cancellation_sequence = property(lambda self: self._locked('_cancel_sequence'))
    replay_cursor = property(lambda self: self._locked('_replay_cursor'))

    def advance_replay_cursor(self, replay_cursor: int) -> None:
        merged = int(_call('dw_context_advance_cursor', {'current': self.replay_cursor, 'replay_cursor': replay_cursor}, strict=False))
        with self._state_lock: self._replay_cursor = max(self._replay_cursor, merged)

    def _observe(self, op, data):
        with self._state_lock: cur, seq, reason = self._replay_cursor, self._cancel_sequence, self._cancel_reason
        res = _call(op, {'payload': dict(data) if isinstance(data, Mapping) else None,
                         'replay_cursor': cur, 'cancel_sequence': seq, 'cancel_reason': reason}, strict=False)
        if res['authority_lost']:
            self._authority_lost.set()
            return
        with self._state_lock:
            self._replay_cursor = max(self._replay_cursor, res['replay_cursor'])
            if res['cancel_requested'] and res['cancel_sequence'] >= self._cancel_sequence:
                self._cancel_sequence, self._cancel_reason = res['cancel_sequence'], res['cancel_reason']
        if res['cancel_requested']:
            self._cancel_requested.set()

    def observe_claim_state(self, state: Mapping[str, Any]) -> None: self._observe('dw_context_observe_state', state)
    def observe_heartbeat(self, response: Mapping[str, Any]) -> None: self._observe('dw_context_observe_heartbeat', response)
    def mark_authority_lost(self) -> None: self._authority_lost.set()

    def _gate(self, mode, **extra):
        return _call('dw_context_gate', {
            'mode': mode, **_claim_ref(self.claim), 'local_authority_lost': self._authority_lost.is_set(),
            'shutdown_set': bool(self.shutdown_event is not None and self.shutdown_event.is_set()),
            'cancel_requested': self.cancellation_requested, 'cancel_reason': self.cancellation_reason, **extra})

    def publication_claim(self, *, terminal: bool = False, draining: bool = False) -> dict[str, Any]:
        return self._gate('publication_claim', terminal=terminal, draining=draining)

    def checkpoint(self, *, allow_cancelled: bool = False) -> None:
        self._gate('checkpoint', allow_cancelled=allow_cancelled)


WorkerJobHandler = Callable[[WorkerExecutionContext, Mapping[str, Any]], WorkerJobOutcome | WorkerJobSuspension]
WorkerFailureHandler = Callable[[WorkerExecutionContext, Mapping[str, Any], Exception], WorkerJobOutcome | WorkerJobSuspension]


@dataclass(frozen=True, slots=True)
class WorkerKindRegistration:
    task_kind: str
    handler: WorkerJobHandler
    safety: WorkerKindSafety = field(default_factory=WorkerKindSafety)
    cancel_handler: WorkerJobHandler | None = None
    failure_handler: WorkerFailureHandler | None = None
    completion_handler: Callable[[WorkerExecutionContext, Mapping[str, Any], WorkerJobOutcome, int], Mapping[str, Any]] | None = None

    def __post_init__(self) -> None:
        _call('dw_validate_kind_registration', {
            'task_kind': self.task_kind, 'handler_callable': callable(self.handler), 'safety_valid': isinstance(self.safety, WorkerKindSafety),
            'callbacks_valid': all(cb is None or callable(cb) for cb in (self.cancel_handler, self.failure_handler, self.completion_handler))}, strict=False)


class WorkerJobStore(Protocol):
    def claim_next(self, *, worker_id: str, task_kinds: tuple[str, ...], now_ms: int, lease_ms: int, claim_id: str | None = None) -> Mapping[str, Any] | None: ...
    def claim_state(self, claim: WorkerJobClaim, *, now_ms: int) -> Mapping[str, Any]: ...
    def heartbeat(self, claim: WorkerJobClaim, *, now_ms: int, lease_ms: int, replay_cursor: int) -> Mapping[str, Any]: ...
    def complete(self, claim: WorkerJobClaim, *, now_ms: int, outcome: WorkerJobOutcome) -> Mapping[str, Any]: ...
    def defer(self, claim: WorkerJobClaim, *, now_ms: int, outcome: WorkerJobSuspension, observed_cancel_sequence: int) -> Mapping[str, Any]: ...


def _storage_command_id(label: str, *parts: object) -> str:
    return str(_call('dw_storage_command_id', {'label': label, 'parts': [str(p) for p in parts]}))

def _claim_ref(claim: WorkerJobClaim) -> dict[str, Any]:
    return {'task_id': claim.task_id, 'worker_id': claim.worker_id, 'fencing_token': claim.fencing_token}


class StorageWorkerJobStore:
    def __init__(self, *, client_factory=None):
        if client_factory is not None:
            if not callable(client_factory):
                raise TypeError('Worker client factory must be callable')
            self._client = client_factory

    @staticmethod
    def _client(*, write: bool = False) -> Any:
        from lib.storage import get_storage_client
        return get_storage_client(write=write)

    def _rpc(self, action, **params):
        req = _call('dw_build_store_request', {'action': action, **params})
        return (self._client(write=True).command(req['operation'], req['payload'], req['command_id'])
                if req['write'] else self._client().query(req['operation'], req['payload']))

    def claim_next(self, *, worker_id: str, task_kinds: tuple[str, ...], now_ms: int, lease_ms: int, claim_id: str | None = None):
        return self._rpc('claim_next', worker_id=worker_id, task_kinds=list(task_kinds), now_ms=now_ms, lease_ms=lease_ms, claim_id=claim_id)

    def claim_horizon(self, *, task_kinds: tuple[str, ...]) -> int | None:
        ans = self._rpc('claim_horizon', task_kinds=list(task_kinds))
        return _call('dw_parse_claim_horizon', {'answer': dict(ans) if isinstance(ans, Mapping) else None}, strict=False)

    def claim_state(self, claim: WorkerJobClaim, *, now_ms: int): return self._rpc('claim_state', **_claim_ref(claim), now_ms=now_ms)
    def heartbeat(self, claim: WorkerJobClaim, *, now_ms: int, lease_ms: int, replay_cursor: int):
        return self._rpc('heartbeat', **_claim_ref(claim), now_ms=now_ms, lease_ms=lease_ms, replay_cursor=replay_cursor)
    def complete(self, claim: WorkerJobClaim, *, now_ms: int, outcome: WorkerJobOutcome):
        return self._rpc('complete', **_claim_ref(claim), now_ms=now_ms, terminal_status=outcome.status,
                         result_ref=outcome.result_ref, error=dict(outcome.error), replay_cursor=outcome.replay_cursor)
    def defer(self, claim: WorkerJobClaim, *, now_ms: int, outcome: WorkerJobSuspension, observed_cancel_sequence: int):
        return self._rpc('defer', **_claim_ref(claim), now_ms=now_ms, available_at_ms=outcome.available_at_ms,
                         replay_cursor=outcome.replay_cursor, observed_cancel_sequence=observed_cancel_sequence, observed_wake_sequence=claim.wake_sequence)


@dataclass(frozen=True, slots=True)
class WorkerRunResult:
    state: WorkerRunState
    task_id: str = ''
    task_kind: str = ''
    fencing_token: int = 0
    detail: str = ''


class SynchronousWorkerRunner:
    def __init__(self, *, worker_id: str, store: WorkerJobStore, registrations: Iterable[WorkerKindRegistration],
                 lease_ms: int = 60_000, heartbeat_interval_ms: int = 20_000, now_ms: Callable[[], int] | None = None,
                 control_signals=None, startup: TaskStartupIntervals | None = None, placement: Callable[[WorkerExecutionContext], bool] | None = None) -> None:
        regs = list(registrations)
        cfg = _call('dw_validate_runner_config', {'worker_id': worker_id, 'lease_ms': lease_ms,
                    'heartbeat_interval_ms': heartbeat_interval_ms, 'task_kinds': [r.task_kind for r in regs]}, strict=False)
        self.worker_id, self.store, self.lease_ms, self.heartbeat_interval_ms = cfg['worker_id'], store, lease_ms, heartbeat_interval_ms
        self._registrations, self._now_ms = {r.task_kind: r for r in regs}, now_ms or (lambda: int(time.time() * 1000))
        self._control_signals, self._placement, self._startup = control_signals, placement, startup

    def _resolve_kinds(self, *, require):
        return tuple(_call('dw_resolve_claimable_kinds', {'require': require,
            'registrations': [{'task_kind': k, 'safety': r.safety._as_dict()} for k, r in self._registrations.items()]})['claimable'])

    claimable_task_kinds = property(lambda self: self._resolve_kinds(require=False))
    def require_claimable_task_kinds(self) -> tuple[str, ...]: return self._resolve_kinds(require=True)

    @staticmethod
    def _run_result(state, claim=None, *, detail=''):
        return (WorkerRunResult(state=state, detail=detail) if claim is None else
                WorkerRunResult(state=state, task_id=claim.task_id, task_kind=claim.task_kind, fencing_token=claim.fencing_token, detail=detail))

    @staticmethod
    def _failed_outcome(exc, replay_cursor):
        return WorkerJobOutcome(**_call('dw_build_failed_outcome', {'exc_message': str(exc), 'exc_type': type(exc).__name__, 'replay_cursor': replay_cursor}))

    @staticmethod
    def _validate_handler_outcome(context, outcome, *, allow_cancelled=False):
        if not isinstance(outcome, (WorkerJobOutcome, WorkerJobSuspension)):
            raise WorkerProtocolError("worker handler returned an invalid outcome")
        context.advance_replay_cursor(outcome.replay_cursor)
        context.checkpoint(allow_cancelled=allow_cancelled)
        return outcome

    def _settle_cancellation(self, reg, ctx, payload):
        if reg.cancel_handler is None:
            return WorkerJobOutcome(**_call('dw_default_cancel_outcome', {'cancel_reason': ctx.cancellation_reason, 'replay_cursor': ctx.replay_cursor}))
        observed_seq = ctx.cancellation_sequence
        try:
            ctx.checkpoint(allow_cancelled=True)
            out = self._validate_handler_outcome(ctx, reg.cancel_handler(ctx, payload), allow_cancelled=True)
            if isinstance(out, WorkerJobSuspension):
                return WorkerJobSuspension(out.available_at_ms, out.replay_cursor, observed_seq)
            if out.status != "cancelled":
                raise WorkerProtocolError("domain cancellation did not settle cancelled")
            return out
        except WorkerLeaseLost:
            raise
        except Exception as exc:
            raise WorkerDomainSettlementUnknown("Domain cancellation settlement is unconfirmed") from exc

    def _settle_failure(self, reg, ctx, payload, exc):
        if reg.failure_handler is None:
            return self._failed_outcome(exc, ctx.replay_cursor)
        try:
            ctx.checkpoint()
            return self._validate_handler_outcome(ctx, reg.failure_handler(ctx, payload, exc))
        except WorkerCancellationRequested:
            return self._settle_cancellation(reg, ctx, payload)
        except WorkerLeaseLost:
            raise
        except Exception as err:
            raise WorkerDomainSettlementUnknown("Domain failure settlement is unconfirmed") from err

    def _start_heartbeat_monitor(self, ctx):
        wake, stop = threading.Event(), threading.Event()
        stop.set = lambda _s=threading.Event.set: (_s(stop), wake.set()) and None
        unsubscribe = self._control_signals.subscribe(ctx.claim.task_id, wake) if self._control_signals is not None else lambda: None
        if self._control_signals is not None: wake.set()
        def monitor():
            try:
                while not stop.is_set():
                    wake.wait(self.heartbeat_interval_ms / 1000.0)
                    wake.clear()
                    if stop.is_set(): return
                    try:
                        ctx.observe_heartbeat(self.store.heartbeat(
                            ctx.claim, now_ms=self._now_ms(), lease_ms=self.lease_ms, replay_cursor=ctx.replay_cursor))
                    except Exception as exc:
                        logger.debug('[DurableWorker] heartbeat error task=%s: %s', ctx.claim.task_id, exc)
                        if not is_transient_storage_error(exc): ctx.mark_authority_lost()
                    if ctx.authority_lost: return
            finally: unsubscribe()
        thread = threading.Thread(target=monitor, name=f'durable-worker-heartbeat:{ctx.claim.task_id}', daemon=True)
        try: thread.start()
        except BaseException:
            unsubscribe()
            raise
        return stop, thread

    @contextmanager
    def _supervised(self, ctx):
        stop, monitor = self._start_heartbeat_monitor(ctx)
        try: yield
        finally: stop.set(); monitor.join()

    def _wait_for_store(self, operation):
        wake = threading.Event()
        while True:
            try: return operation()
            except Exception as exc:
                if not is_transient_storage_error(exc): raise
                wake.wait(self.heartbeat_interval_ms / 1000.0)

    def _suspend(self, claim, outcome):
        try:
            now_ms = self._now_ms()
            defer = lambda: self.store.defer(claim, now_ms=now_ms, outcome=outcome, observed_cancel_sequence=outcome.acknowledged_cancel_sequence)
            deferred = self._wait_for_store(defer) if _call('dw_is_process_bound_worker', {'worker_id': claim.worker_id}) else defer()
        except Exception as exc:
            logger.exception("[DurableWorker] suspension result unknown job=%s", claim.task_id)
            return self._run_result("suspension_unconfirmed", claim, detail=f"suspension storage result is unknown: {type(exc).__name__}")
        return WorkerRunResult(**_call('dw_eval_defer_result', {'response': dict(deferred) if isinstance(deferred, Mapping) else None,
                                       **_claim_ref(claim), 'task_kind': claim.task_kind}, strict=False))

    def _apply_step(self, step, claim, outcome=None):
        action = step['action']
        if action == 'suspend_now':
            return self._suspend(claim, WorkerJobSuspension(self._now_ms(), step['replay_cursor'], step['acknowledged_cancel_sequence']))
        if action == 'return_result':
            return WorkerRunResult(**step['result'])
        return self._suspend(claim, outcome) if action == 'suspend_outcome' else None

    def run_once(self, *, shutdown_event: threading.Event | None = None) -> WorkerRunResult:
        if shutdown_event is not None and shutdown_event.is_set():
            return self._run_result('idle', detail='Worker is quiescing')
        task_kinds, claim_now, claim_id = self.require_claimable_task_kinds(), self._now_ms(), uuid4().hex
        if (document := self._wait_for_store(lambda: self.store.claim_next(
                worker_id=self.worker_id, task_kinds=task_kinds, now_ms=claim_now, lease_ms=self.lease_ms, claim_id=claim_id))) is None:
            return self._run_result("idle")
        try:
            claim = WorkerJobClaim.from_document(document, expected_worker_id=self.worker_id)
        except WorkerProtocolError as exc:
            return self._run_result("protocol_error", detail=str(exc))
        result = None
        try:
            result = self._execute_claim(claim, task_kinds, shutdown_event)
            return result
        finally:
            plan = _call('dw_eval_final_release_plan', {'worker_id': claim.worker_id, 'lease_ms': self.lease_ms,
                         'result_state': None if result is None else result.state, 'replay_cursor': claim.replay_cursor})
            if plan['should_release'] and self._suspend(
                    claim, WorkerJobSuspension(self._now_ms() + plan['delay_ms'], plan['replay_cursor'])).state == 'suspension_unconfirmed':
                logger.error('[DurableWorker] joined claim release unconfirmed job=%s', claim.task_id)

    def _execute_claim(self, claim, task_kinds, shutdown_event):
        reg = self._registrations.get(claim.task_kind)
        if not (check := _call('dw_check_claimed_kind', {**_claim_ref(claim), 'task_kind': claim.task_kind, 'task_kinds': list(task_kinds),
                'has_registration': reg is not None, 'safety_ready': bool(reg and reg.safety.production_ready)}))['ok']:
            return WorkerRunResult(**check['result'])
        ctx = WorkerExecutionContext(claim, shutdown_event=shutdown_event,
                                     startup=self._startup if self._startup is not None else TaskStartupIntervals())
        snap = lambda **extra: {**_claim_ref(claim), 'task_kind': claim.task_kind, 'replay_cursor': ctx.replay_cursor,
                                'cancel_sequence': ctx.cancellation_sequence, 'authority_lost': ctx.authority_lost,
                                'cancel_requested': ctx.cancellation_requested,
                                'shutdown_set': bool(shutdown_event is not None and shutdown_event.is_set()), **extra}
        if shutdown_event is not None and shutdown_event.is_set():
            return self._suspend(claim, WorkerJobSuspension(self._now_ms(), ctx.replay_cursor, ctx.cancellation_sequence))
        try:
            with ctx.startup.measure('claim_proof'):
                ctx.observe_claim_state(self._wait_for_store(lambda: self.store.claim_state(claim, now_ms=self._now_ms())))
        except Exception as exc:
            logger.debug('[DurableWorker] initial claim proof failed task=%s: %s', claim.task_id, exc)
            ctx.mark_authority_lost()
        if (early := self._apply_step(_call('dw_eval_pre_execution_step', snap()), claim)) is not None:
            return early

        outcome, settlement_unknown, released = None, "", False
        with self._supervised(ctx):
            try:
                if self._placement is not None and not ctx.cancellation_requested and self._placement(ctx):
                    released = True
                elif ctx.cancellation_requested:
                    outcome = self._settle_cancellation(reg, ctx, claim.payload)
                else:
                    try:
                        outcome = self._validate_handler_outcome(ctx, reg.handler(ctx, claim.payload))
                    except WorkerCancellationRequested:
                        outcome = self._settle_cancellation(reg, ctx, claim.payload)
                    except (WorkerLeaseLost, WorkerDomainSettlementUnknown):
                        raise
                    except Exception as exc:
                        logger.exception("[DurableWorker] handler failed task=%s", claim.task_id)
                        outcome = self._settle_failure(reg, ctx, claim.payload, exc)
            except WorkerLeaseLost:
                ctx.mark_authority_lost()
            except WorkerDomainSettlementUnknown as exc:
                settlement_unknown = str(exc)
                logger.exception("[DurableWorker] domain settlement unknown task=%s", claim.task_id)

        step = _call('dw_eval_post_execution_step', snap(
            released=released, settlement_unknown=settlement_unknown,
            outcome_kind='none' if outcome is None else ('suspension' if isinstance(outcome, WorkerJobSuspension) else 'outcome'),
            outcome_status=outcome.status if isinstance(outcome, WorkerJobOutcome) else ''))
        if (applied := self._apply_step(step, claim, outcome)) is not None:
            return applied
        if step['action'] == 'late_cancel_cleanup':
            with self._supervised(ctx):
                try:
                    outcome = self._settle_cancellation(reg, ctx, claim.payload)
                except WorkerLeaseLost:
                    return self._run_result("lease_lost", claim)
                except WorkerDomainSettlementUnknown as exc:
                    return self._run_result("settlement_unconfirmed", claim, detail=str(exc))
            if ctx.authority_lost:
                return self._run_result("lease_lost", claim)
            if isinstance(outcome, WorkerJobSuspension):
                return self._suspend(claim, outcome)
        try:
            terminal = (reg.completion_handler(ctx, claim.payload, outcome, self._now_ms())
                        if reg.completion_handler is not None else self.store.complete(claim, now_ms=self._now_ms(), outcome=outcome))
            return WorkerRunResult(**_call('dw_eval_terminal_result', {
                **_claim_ref(claim), 'task_kind': claim.task_kind, 'outcome_status': outcome.status,
                'response_is_mapping': isinstance(terminal, Mapping), 'response': dict(terminal) if isinstance(terminal, Mapping) else None}, strict=False))
        except Exception as exc:
            logger.exception("[DurableWorker] terminal storage result is unknown job=%s", claim.task_id)
            return self._run_result("terminal_unconfirmed", claim, detail=f"terminal storage result is unknown: {type(exc).__name__}")


__all__ = ["StorageWorkerJobStore", "SynchronousWorkerRunner", "WorkerCancellationRequested", "WorkerConfigurationError",
           "WorkerDomainSettlementUnknown", "WorkerExecutionContext", "WorkerJobClaim", "WorkerJobOutcome", "WorkerJobStore",
           "WorkerJobSuspension", "WorkerKindRegistration", "WorkerKindSafety", "WorkerLeaseLost", "WorkerProtocolError", "WorkerRunResult"]
