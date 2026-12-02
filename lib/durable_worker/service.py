"""Demand-driven execution of canonical leased jobs (thin shell over Rust state machine)."""

from dataclasses import dataclass, field
import threading, time, uuid

from lib.durable_worker import StorageWorkerJobStore, SynchronousWorkerRunner
from lib.error_envelope import _rust_bridge as _bridge
from lib.identity import PrincipalContext
from lib.log import get_logger
from lib.observability import TaskStartupIntervals
from lib.storage.commit_events import subscribe_committed_operations
from tofu_workers.executor import DemandThreadPoolExecutor

logger = get_logger(__name__)
_call = _bridge.call


@dataclass
class _ClaimObservation:
    known: threading.Event = field(default_factory=threading.Event)
    claimed: bool = False
    claimable_in_ms: int | None = None
    hinted_at: tuple[int, float] | None = None
    startup: TaskStartupIntervals = field(default_factory=TaskStartupIntervals)
    placement: object | None = None


class _ObservedJobStore(StorageWorkerJobStore):
    def __init__(self, factory, observation, wake):
        super().__init__(client_factory=factory)
        self._claim_started, self._observation, self._wake = False, observation, wake

    def claim_next(self, **arguments):
        obs = self._observation
        if obs.hinted_at is not None:
            obs.startup.add('claim_wake', obs.hinted_at)
            obs.hinted_at = None
        if self._claim_started: delay = 0
        else:
            with obs.startup.measure('claim_horizon'): delay = self.claim_horizon(task_kinds=arguments['task_kinds'])
        document = None
        if delay == 0:
            self._claim_started = True
            with obs.startup.measure('claim_next'): document = super().claim_next(**arguments)
            self._claim_started = False
        obs.claimed, obs.claimable_in_ms = document is not None, delay
        obs.known.set()
        self._wake.set()
        return document


def _next_probe(obs, now, policy):
    return _call('dw_service_next_probe', {'known': obs.known.is_set(), 'claimed': bool(obs.claimed),
                 'claimable_in_ms': obs.claimable_in_ms, 'now': now, 'failure_backoff_ms': policy['failureBackoffMilliseconds'],
                 'horizon_reanchor_ms': policy['horizonReanchorMilliseconds']})


class DurableWorkerService:
    def __init__(self, *, principal, client_factory, registrations, max_workers, now_ms, policy, wake_source=None, claim_gate=None):
        self._wake_source, self._claim_gate = wake_source, claim_gate
        self._placement = claim_gate if callable(getattr(claim_gate, 'place', None)) else None
        self._policy = policy = dict(policy)
        _call('dw_validate_service_config', {'principal_is_context': isinstance(principal, PrincipalContext),
              'principal': principal.to_payload() if isinstance(principal, PrincipalContext) else None,
              'control_scope': policy.get('controlScope'), 'max_workers': max_workers}, strict=False)
        self.principal, self.max_workers = principal, max_workers
        self._factory, self._now_ms, self._registrations = client_factory, now_ms, tuple(registrations)
        from lib.storage.worker_process import worker_process_id
        self._worker_prefix = worker_process_id(uuid.uuid4().hex, legacy_prefix=policy['threadNamePrefix']).rsplit(':', 1)[0] + ':'
        self._stop, self._wake, self._claim_hint = threading.Event(), threading.Event(), threading.Event()
        self._hinted_at, self._lock, self._thread, self._state = None, threading.Lock(), None, 'new'
        self._startup_done, self._startup_error, self._active, self._high_water = threading.Event(), None, 0, 0
        self._runner(_ClaimObservation()).require_claimable_task_kinds()

    def _runner(self, obs):
        p = self._policy
        return SynchronousWorkerRunner(
            worker_id=self._worker_prefix + uuid.uuid4().hex, store=_ObservedJobStore(self._factory, obs, self._wake),
            registrations=self._registrations, now_ms=self._now_ms, lease_ms=p['workerLeaseMilliseconds'],
            heartbeat_interval_ms=p['heartbeatIntervalMilliseconds'], startup=obs.startup,
            control_signals=self._wake_source.signals if self._wake_source else None,
            placement=None if self._placement is None else lambda ctx: self._place(obs, ctx))

    def _place(self, obs, ctx):
        obs.placement = self._placement.place(ctx, stopping=self._stop)
        return obs.placement.released

    def snapshot(self):
        with self._lock:
            return {'state': self._state, 'idleWorkers': self.max_workers, 'inflight': self._active, 'highWater': self._high_water}

    def start(self):
        with self._lock:
            step = _call('dw_service_lifecycle_transition', {'action': 'start_begin', 'state': self._state})
            if step['action'] == 'return_false': return False
            launched = bool(step['launched'])
            if step['action'] == 'launch':
                thread = threading.Thread(target=self._coordinate, name=self._policy['threadNamePrefix'] + '-coordinator', daemon=True)
                self._thread, self._state = thread, step['next_state']
                try: thread.start()
                except BaseException:
                    self._thread, self._state = None, 'new'
                    raise
        self._startup_done.wait()
        with self._lock:
            if self._startup_error is not None: raise self._startup_error
            return bool(_call('dw_service_lifecycle_transition', {'action': 'start_finish', 'state': self._state, 'launched': launched})['launched'])

    def stop(self, *, timeout=None):
        with self._lock:
            self._state = _call('dw_service_lifecycle_transition', {'action': 'stop_begin', 'state': self._state})['next_state']
            thread = self._thread
            self._stop.set()
            self._wake.set()
        for hook in (self._placement, self._wake_source):
            if hook is not None: hook.interrupt()
        if thread is None: return True
        if thread is threading.current_thread():
            raise RuntimeError('Durable worker service cannot join its coordinator from itself')
        thread.join(timeout)
        return not thread.is_alive()

    def wake(self): self._wake.set()

    def _hint(self, _operation):
        with self._lock:
            self._hinted_at = TaskStartupIntervals.instant() if self._hinted_at is None else self._hinted_at
            self._claim_hint.set()
        self._wake.set()

    def _execute(self, obs):
        try: return self._runner(obs).run_once(shutdown_event=self._stop)
        finally:
            if obs.placement is not None: self._placement.leave(obs.placement)

    def _finished(self, futures, now):
        items = []
        for future in [f for f in futures if f.done()]:
            obs = futures.pop(future)
            try: res = future.result()
            except Exception as exc:
                logger.warning('[DurableWorker] worker execution unavailable: %s', type(exc).__name__)
                items.append({'ok': False})
            else:
                items.append({'ok': True, 'claimed': bool(obs.claimed), 'state': res.state, 'task_id': res.task_id, 'detail': res.detail})
        if not items: return now, False
        reaped = _call('dw_service_reap_outcomes', {'items': items, 'now': now, 'failure_backoff_ms': self._policy['failureBackoffMilliseconds']})
        for msg in reaped['warnings']: logger.warning('%s', msg)
        return reaped['backoff_until'], bool(reaped['settled'])

    def _coordinate(self):
        p, futures, pending, due, backoff_until, failure, unsubscribe = self._policy, {}, None, 0.0, 0.0, None, lambda: None
        try:
            unsubscribe = (self._wake_source.start(self._hint) if self._wake_source
                           else subscribe_committed_operations(p['claimWakeOperations'], self._hint))
            with DemandThreadPoolExecutor(max_workers=self.max_workers, thread_name_prefix=p['threadNamePrefix']) as executor:
                try:
                    with self._lock:
                        if self._stop.is_set(): return
                        self._state = 'running'
                        self._startup_done.set()
                    while not self._stop.is_set():
                        self._wake.clear()
                        now = time.monotonic()
                        reaped_until, settled = self._finished(futures, now)
                        admitted, gate_wait = (self._claim_gate.admit(running=sum(1 for v in futures.values() if v.claimed),
                                               inflight=len(futures)) if self._claim_gate is not None else (True, None))
                        p_known = pending is not None and pending.known.is_set()
                        step = _call('dw_service_coordinator_step', {
                            'now': now, 'backoff_until': backoff_until, 'reaped_until': reaped_until, 'settled': settled, 'due': due,
                            'has_pending': pending is not None, 'pending_known': p_known,
                            'pending_resolved': p_known or (pending is not None and all(v is not pending for v in futures.values())),
                            'pending_claimed': bool(pending and pending.claimed), 'pending_claimable_in_ms': None if pending is None else pending.claimable_in_ms,
                            'admitted': bool(admitted), 'claim_hint_set': self._claim_hint.is_set(),
                            'failure_backoff_ms': p['failureBackoffMilliseconds'], 'horizon_reanchor_ms': p['horizonReanchorMilliseconds']})
                        backoff_until, due = step['backoff_until'], step['due']
                        pending = None if step['clear_pending'] else pending
                        if step['should_submit']:
                            with self._lock:
                                self._claim_hint.clear()
                                hinted_at, self._hinted_at = self._hinted_at, None
                            pending = _ClaimObservation(hinted_at=hinted_at)
                            future = executor.submit(self._execute, pending)
                            futures[future] = pending
                            future.add_done_callback(lambda _: self._wake.set())
                        with self._lock:
                            self._active, self._high_water = len(futures), max(self._high_water, len(futures))
                        wait = None if step['wait_deadline'] is None else max(0.0, step['wait_deadline'] - time.monotonic())
                        self._wake.wait(gate_wait if (gate_wait is not None and (wait is None or gate_wait < wait)) else wait)
                finally:
                    self._stop.set()
                    executor.shutdown(wait=True, cancel_futures=True)
        except BaseException as exc:
            failure = exc
            logger.exception('[DurableWorker] coordinator failed')
        finally:
            try: unsubscribe()
            except BaseException as exc:
                failure = exc if failure is None else failure
                logger.exception('[DurableWorker] wake source cleanup failed')
            finally:
                with self._lock:
                    self._active, self._state = 0, 'failed' if failure is not None else 'stopped'
                    if not self._startup_done.is_set():
                        self._startup_error = failure
                        self._startup_done.set()
