"""lib/swarm/scheduler.py — DAG-based streaming agent schedulers."""

import queue
import threading
import time
from collections import deque
from collections.abc import Callable, Generator
from lib.agent_core.worker_executor import RecoverableAgentExecutor

from lib.log import get_logger
from lib.swarm._rust_bridge import daemon_epoch as _daemon_epoch
from lib.swarm._rust_bridge import defer_drop as _defer_drop
from lib.swarm._rust_bridge import op as _rust_op
from lib.swarm.agent import SubAgent
from lib.llm.llm_errors import AbortedError
from lib.swarm.liveness import ProgressBeacon, thread_progress_sink
from lib.swarm.protocol import (
    SubAgentResult,
    SubAgentStatus,
    SubTaskSpec,
)
from lib.swarm.rate_limiter import RateLimiter
from lib.swarm.resource_policy import (
    swarm_max_parallel,
    swarm_max_retries,
)

logger = get_logger(__name__)
_dag_rust = _rust_op("dag")


# Import resolve_execution_order — avoid circular import by importing at


class SwarmExecutorHandoffError(RuntimeError):
    """At least one accepted reservation was refused by the executor."""


class StreamingScheduler:
    """Dependency-aware streaming agent scheduler."""

    def __init__(self, *,
                 agent_factory: Callable[[SubTaskSpec], SubAgent],
                 rate_limiter: RateLimiter | None = None,
                 max_parallel: int = 8,
                 abort_check: Callable | None = None,
                 default_retries: int = 1,
                 on_agent_complete: Callable | None = None,
                 on_agent_start: Callable | None = None,
                 on_retry: Callable | None = None,
                 progress_beacon: ProgressBeacon | None = None,
                 max_total_agents: int | None = None,
                 before_admission: Callable[[], None] | None = None):
        """Parameters"""
        self._factory = agent_factory
        self._rate_limiter = rate_limiter
        self._abort_check = abort_check or (lambda: False)
        retry_ceiling = swarm_max_retries()
        try:
            requested_retries = max(0, int(default_retries))
        except (TypeError, ValueError, OverflowError):
            requested_retries = retry_ceiling
        self._default_retries = min(requested_retries, retry_ceiling)
        self._on_complete = on_agent_complete
        self._on_start = on_agent_start

        self._before_admission = before_admission
        self._on_retry = on_retry
        self._beacon = progress_beacon or ProgressBeacon()

        parallel_ceiling = swarm_max_parallel()
        try:
            requested_parallel = max(1, int(max_parallel))
        except (TypeError, ValueError, OverflowError):
            requested_parallel = parallel_ceiling
        self.max_parallel = min(requested_parallel, parallel_ceiling)
        self.max_total_agents = 0  # accepted work is not a retained-result quota
        self._pool = RecoverableAgentExecutor(
            max_workers=self.max_parallel, queue_capacity=0,
            max_abandoned_workers=max(1, self.max_parallel),
            thread_name_prefix='swarm-stream', metric_pool='swarm')

        # Internal state — guarded by _lock; DAG readiness owned by Rust SchedulerDagState.
        self._lock = threading.Lock()
        self._wave_lock = threading.Lock()
        self._closing = False  # guarded by _wave_lock
        self._worker_start = {}  # spec object identity -> live wave admission callback
        self._dag_handle = _dag_rust("create")["handle"]
        self._dag_epoch = _daemon_epoch()
        self._pending: dict[int, SubTaskSpec] = {}
        self._running: dict[str, SubTaskSpec] = {}
        self._recovery_submissions: set[int] = set()
        self._recovery_submission_refused = False
        self._running_drained = threading.Condition(self._lock)
        self._started_at: dict[str, float] = {}
        self._completed: dict[str, tuple[SubTaskSpec, SubAgentResult]] = {}
        self._all_results: list[tuple[SubTaskSpec, SubAgentResult]] = []
        self._results_queue: queue.Queue = queue.Queue(
            maxsize=self.max_total_agents)

    def __del__(self, _defer=_defer_drop):
        handle = getattr(self, "_dag_handle", None)
        if handle is not None and _defer is not None:
            _defer("dag", {"action": "drop", "handle": handle}, self._dag_epoch)

    # ── Public API ───────────────────────────────────

    def add_specs(self, specs: list[SubTaskSpec],
                  inject_deps: bool = True, *, before_enqueue=None,
                  preserve_on_submit_refusal=False) -> list[SubTaskSpec]:
        """Add specs and immediately launch any whose deps are satisfied."""
        from lib.swarm.planner import AgentDependencyCycleError, resolve_execution_order

        logger.info('[Scheduler] add_specs called with %d spec(s): %s',
                     len(specs), [(s.id, s.role) for s in specs])

        # ── Dedup + cycle-check + add: all under one lock to prevent
        #    TOCTOU races with _run_one threads completing concurrently.
        #    resolve_execution_order is pure (no I/O) so safe under lock.

        # Cycle check first (outside lock — pure function on new specs only)
        try:
            resolve_execution_order(specs)
        except AgentDependencyCycleError as e:
            logger.error('[Scheduler] Cycle detected when adding specs: %s', e, exc_info=True)
            raise AgentDependencyCycleError(f'Cannot add specs: {e}') from e

        with self._wave_lock:
            if self._closing:
                raise AbortedError('Swarm scheduler has closed wave admission')
            return self._accept_specs(specs, before_enqueue, preserve_on_submit_refusal)

    def _accept_specs(self, specs, before_enqueue, preserve_on_submit_refusal):
        with self._lock:
            existing = [
                {"id": sid, "objective": done_spec.objective}
                for sid, (done_spec, _done_result) in self._completed.items()
            ]
            existing.extend(
                {"id": s.id, "objective": s.objective}
                for s in self._pending.values()
            )
            existing.extend(
                {"id": s_id, "objective": getattr(running_spec, "objective", "")}
                for s_id, running_spec in self._running.items()
            )
            candidates = [
                {
                    "id": s.id,
                    "objective": s.objective,
                    "retained_agent_id": s.retained_agent_id or "",
                    "depends_on": list(s.depends_on or []),
                }
                for s in specs
            ]
            dedup = _dag_rust(
                "dedup_specs",
                candidates=candidates,
                existing=existing,
                has_before_enqueue=before_enqueue is not None,
            )
            deduped_specs = [specs[idx] for idx in dedup["accepted_indices"]]
            for idx in dedup["dropped_indices"]:
                s = specs[idx]
                logger.debug(
                    '[Scheduler] Skipping duplicate spec %s (%s): '
                    'objective already covered', s.id, s.objective[:60])

            if not deduped_specs:
                logger.debug('[Scheduler] All %d specs were duplicates, nothing to add',
                             len(specs))
                return []

            if len(deduped_specs) < len(specs):
                logger.debug('[Scheduler] Deduped %d → %d specs',
                             len(specs), len(deduped_specs))

            specs = deduped_specs
            for sid, dep_id in dedup["unknown_deps"]:
                logger.warning(
                    '[Scheduler] Spec %s depends on unknown %s, ignoring dep',
                    sid, dep_id)

        # Stop and completion can still take the state lock while persistence
        # waits. The wave lock excludes idle-close until actual handoff.
        worker_start = before_enqueue(specs) if before_enqueue is not None else None
        with self._lock:
            if before_enqueue is not None and self._abort_check():
                raise AbortedError('Swarm stopped before enqueue')
            if self._completed:
                _dag_rust("preload_completed", handle=self._dag_handle,
                          ids=list(self._completed.keys()))
            for spec in specs:
                if preserve_on_submit_refusal:
                    self._recovery_submissions.add(id(spec))
                if worker_start is not None:
                    self._worker_start[id(spec)] = worker_start
                self._enqueue_locked(spec)
            logger.debug('[Scheduler] After add: pending=%d running=%d completed=%d',
                         len(self._pending), len(self._running), len(self._completed))
            ready = self._reserve_ready_locked()
        refused = (self._submit_ready(ready, preserve_on_refusal=True) if preserve_on_submit_refusal
                   else self._submit_ready(ready))
        if ((refused and worker_start is not None)
                or (preserve_on_submit_refusal and (refused or self._recovery_submission_refused))):
            raise SwarmExecutorHandoffError('Swarm executor refused an accepted handoff')
        return list(specs)

    def run_until_idle(self, timeout: float | None = None) -> list[tuple[SubTaskSpec, SubAgentResult]]:
        """Block until there are no pending or running specs."""
        logger.info('[Scheduler] run_until_idle START timeout=%s pending=%d running=%d completed=%d',
                     (f'{timeout:.0f}s' if timeout else 'liveness-governed'),
                     len(self._pending), len(self._running), len(self._completed))
        batch: list[tuple[SubTaskSpec, SubAgentResult]] = []
        deadline = (time.monotonic() + timeout) if timeout and timeout > 0 else None
        t0 = time.monotonic()

        while True:
            with self._lock:
                idle = len(self._pending) == 0 and len(self._running) == 0
            if idle:
                logger.debug('[Scheduler] run_until_idle: idle state reached')
                break

            # Liveness, not elapsed time, decides when to give up on a
            # still-running swarm (mirrors iter_completions).
            if not self._beacon.is_making_progress():
                logger.warning(
                    '[Scheduler] run_until_idle: swarm stalled — no activity '
                    'for %.0fs (stall_at=%.0fs), pending=%d running=%d',
                    self._beacon.seconds_since_activity(),
                    self._beacon.stall_timeout,
                    len(self._pending), len(self._running))
                break

            if deadline is not None:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    logger.warning('[Scheduler] run_until_idle hit the caller-'
                                   'supplied %.0fs ceiling after %.1fs, '
                                   'pending=%d running=%d', timeout,
                                   time.monotonic() - t0,
                                   len(self._pending), len(self._running))
                    break
                wait_for = min(remaining, 2.0)
            else:
                wait_for = 2.0

            try:
                item = self._results_queue.get(timeout=wait_for)
                spec, result = item
                logger.debug('[Scheduler] run_until_idle: got result agent=%s status=%s elapsed=%.1fs',
                             spec.id, result.status, time.monotonic() - t0)
                batch.append(item)
            except queue.Empty:
                if self._abort_check():
                    logger.info('[Scheduler] run_until_idle: abort requested, breaking')
                    break

        # Drain any remaining items that arrived
        drained = 0
        while not self._results_queue.empty():
            try:
                batch.append(self._results_queue.get_nowait())
                drained += 1
            except queue.Empty:
                logger.debug('[Scheduler] run_until_idle: queue empty during drain')
                break
        if drained:
            logger.debug('[Scheduler] run_until_idle: drained %d extra results from queue', drained)

        logger.info('[Scheduler] run_until_idle DONE in %.1fs, batch_size=%d',
                     time.monotonic() - t0, len(batch))
        return batch

    @property
    def is_idle(self) -> bool:
        with self._lock:
            return len(self._pending) == 0 and len(self._running) == 0

    @property
    def all_results(self) -> list[tuple[SubTaskSpec, SubAgentResult]]:
        with self._lock:
            return list(self._all_results)

    @property
    def completed_count(self) -> int:
        with self._lock:
            return len(self._completed)

    @property
    def pending_count(self) -> int:
        with self._lock:
            return len(self._pending)

    @property
    def running_count(self) -> int:
        with self._lock:
            return len(self._running)

    def started_at_map(self) -> dict[str, float]:
        """Snapshot of ``agent_id → admitted start instant`` (epoch seconds)."""
        with self._lock:
            return dict(self._started_at)

    def iter_completions(self, poll_interval: float = 0.5,
                         timeout: float | None = None) -> Generator:
        """Yield ``(spec, result)`` one at a time as agents complete."""
        deadline = (time.monotonic() + timeout) if timeout and timeout > 0 else None
        while True:
            # ── Atomic drain + idle check ────────────────────────
            drained: list[tuple[SubTaskSpec, SubAgentResult]] = []
            with self._lock:
                try:
                    while True:
                        drained.append(self._results_queue.get_nowait())
                except queue.Empty:
                    logger.debug('[Scheduler] iter_completions: drained %d results before idle check', len(drained))
                idle = (len(self._pending) == 0
                        and len(self._running) == 0)
                refused = self._recovery_submission_refused

            # Yield outside the lock so callers can call add_specs()
            for item in drained:
                spec_d, result_d = item
                logger.debug('[Scheduler] iter_completions YIELD agent=%s status=%s answer_len=%d',
                             spec_d.id, result_d.status, len(result_d.final_answer or ''))
                yield item

            if refused:
                raise SwarmExecutorHandoffError('Swarm executor refused an accepted handoff')
            if idle and not drained:
                # Roster commit can be in flight even while no spec is yet
                # queued. Confirm idle and close admission in one wave epoch.
                with self._wave_lock, self._lock:
                    if self._recovery_submission_refused:
                        continue
                    if not self._pending and not self._running and self._results_queue.empty():
                        self._closing = True
                        logger.info('[Scheduler] iter_completions: idle, no more results — stopping')
                        return
                continue
            if idle and drained:
                # Got items but now idle — loop once more to confirm
                # nothing new arrived (e.g. from ready reservation
                # triggered by our completions unblocking dependents).
                continue

            # ── Not idle — block-wait for next result ─────────────
            # A running agent is only abandoned when it has gone SILENT past
            # the beacon's stall window — never merely because time passed.
            if not self._beacon.is_making_progress():
                stalled = self._beacon.stalled_agents()
                logger.warning(
                    '[StreamingScheduler] swarm stalled — no activity for '
                    '%.0fs (stall_at=%.0fs); still running=%s, quiet agents=%s',
                    self._beacon.seconds_since_activity(),
                    self._beacon.stall_timeout,
                    sorted(self._running),
                    [(a, round(s)) for a, s, _n in stalled])
                return

            if deadline is not None:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    logger.warning('[StreamingScheduler] iter_completions hit '
                                   'the caller-supplied %.0fs ceiling', timeout)
                    return
                wait_for = min(remaining, poll_interval)
            else:
                wait_for = poll_interval

            with self._running_drained:
                changed = self._running_drained.wait_for(
                    lambda: self._recovery_submission_refused or not self._results_queue.empty(),
                    timeout=wait_for)
            if not changed and self._abort_check():
                return

    def cancel_pending_spec(self, spec_id: str) -> bool:
        """Settle ONE queued spec as cancelled; False when it is not queued (Rust DAG-backed)."""
        with self._lock:
            seq = _dag_rust("cancel_pending_spec", handle=self._dag_handle, spec_id=spec_id)["seq"]
            if seq is None or seq not in self._pending:
                return False
            spec = self._pending.pop(seq)
        result = SubAgentResult(status=SubAgentStatus.CANCELLED.value)
        self._submit_ready(self._record_completion(spec, result))
        return True

    def cancel_pending(self) -> list[SubTaskSpec]:
        """Remove all pending (not-yet-started) specs and return them (Rust DAG-backed)."""
        with self._lock:
            _dag_rust("cancel_all_pending", handle=self._dag_handle)
            cancelled = list(self._pending.values())
            for spec in cancelled:
                self._worker_start.pop(id(spec), None)
                self._recovery_submissions.discard(id(spec))
            self._pending.clear()
            return cancelled

    def wait_for_worker_quiescence(self, timeout=None):
        with self._running_drained:
            return self._running_drained.wait_for(lambda: not self._running, timeout=timeout)

    def shutdown(self, wait: bool = True, timeout: float = 30.0, *, require_quiescence: bool = False):
        """Shut the pool down, by default WAITING for in-flight agents."""
        with self._wave_lock:
            self._closing = True
        if not wait:
            self._pool.shutdown(wait=False)
            return
        self.wait_for_worker_quiescence(timeout=max(0.0, timeout))
        still = self.running_count
        if still:
            logger.warning('[Scheduler] shutdown: %d agent(s) still running '
                           'after %.0fs — releasing pool anyway', still, timeout)
        self._pool.shutdown(wait=require_quiescence)

    # ── Internal helpers ─────────────────────────────

    def _enqueue_locked(self, spec: SubTaskSpec) -> None:
        """Index a pending entry in Rust SchedulerDagState. Caller holds _lock."""
        seq = _dag_rust(
            "enqueue",
            handle=self._dag_handle,
            spec_id=spec.id,
            depends_on=list(spec.depends_on or []),
        )["seq"]
        self._pending[seq] = spec

    def _release_dependents_locked(self, completed_id: str) -> None:
        """Count one settled prerequisite for its waiters in Rust. Caller holds _lock."""
        _dag_rust("release_dependents", handle=self._dag_handle, spec_id=completed_id)

    def _inject_deps_locked(self, spec: SubTaskSpec):
        """Render completed prerequisite evidence via Rust. Caller holds _lock."""
        if not spec.depends_on:
            return None
        completed = {
            dep_id: {
                "id": dep_id,
                "role": dep_spec.role,
                "objective": dep_spec.objective,
                "status": dep_result.status,
                "error_message": dep_result.error_message or "",
                "final_answer": dep_result.final_answer or "",
            }
            for dep_id in spec.depends_on
            if dep_id in self._completed
            for dep_spec, dep_result in (self._completed[dep_id],)
        }
        return _dag_rust(
            "format_dependency_evidence",
            depends_on=list(spec.depends_on),
            completed=completed,
        )

    def _reserve_ready_locked(self):
        """Atomically reserve pending specs with satisfied deps via Rust. Caller holds _lock."""
        if self._abort_check() or self._recovery_submission_refused:
            logger.debug('[Scheduler] ready reservation skipped — admission stopped')
            return []

        ready_pairs = _dag_rust("reserve_ready", handle=self._dag_handle)["ready"]
        launched = []
        for seq, _spec_id in ready_pairs:
            spec = self._pending.pop(seq, None)
            if spec is not None:
                self._running[spec.id] = spec
                launched.append(spec)
        if launched:
            logger.debug('[Scheduler] Reserved %d agent(s); %d still blocked on deps',
                         len(launched), len(self._pending))
        return launched

    def _submit_ready(self, ready, *, preserve_on_refusal=False):
        """Start reserved work without holding the scheduler state lock."""
        pending = deque(ready)
        refused = False
        while pending:
            spec = pending.popleft()
            with self._lock:
                if self._recovery_submission_refused:
                    self._drop_unsubmitted_locked((spec, *pending))
                    return True
            try:
                self._pool.submit(self._run_one, spec)
            except Exception as exc:
                refused = True
                if preserve_on_refusal or id(spec) in self._recovery_submissions:
                    # Recovery has not made these reservations durable. Do not
                    # settle or release dependent work for an unentered child.
                    with self._lock:
                        self._recovery_submission_refused = True
                        self._drop_unsubmitted_locked((spec, *pending))
                    break
                result = SubAgentResult(
                    status=SubAgentStatus.FAILED.value,
                    error_message=f'{type(exc).__name__}: {exc}',
                )
                pending.extend(self._record_completion(spec, result))
        return refused

    def _drop_unsubmitted_locked(self, specs):
        if specs:
            _dag_rust("drop_running", handle=self._dag_handle,
                      spec_ids=[s.id for s in specs])
        for spec in specs:
            self._running.pop(spec.id, None)
            self._worker_start.pop(id(spec), None)
            self._recovery_submissions.discard(id(spec))
        self._running_drained.notify_all()

    def _discard_refused_preparation(self, spec, *, settling=False):
        with self._lock:
            if id(spec) not in self._recovery_submissions:
                return False
            if not self._recovery_submission_refused:
                if settling:
                    # Claim a real preparation outcome before publishing it.
                    # A later refusal cannot retroactively revoke this decision.
                    self._recovery_submissions.discard(id(spec))
                return False
            self._drop_unsubmitted_locked((spec,))
        self._beacon.forget(spec.id)
        return True

    def _claim_recovery_entry(self, spec):
        with self._lock:
            if id(spec) in self._recovery_submissions:
                if self._recovery_submission_refused:
                    raise SwarmExecutorHandoffError('Swarm refusal won before worker admission')
                self._recovery_submissions.discard(id(spec))

    def _mark_admitted(self, spec: SubTaskSpec) -> None:
        """Publish physical execution only after cancellation and dependency checks allow it."""

        self._claim_recovery_entry(spec)
        if self._before_admission is not None:
            self._before_admission()
        with self._lock:
            self._started_at.setdefault(spec.id, time.time())
        # Factory selection and admission are visible before the callback's
        # snapshot. No observer runs under the scheduler lock.
        if self._on_start:
            try:
                self._on_start(spec)
            except Exception as e:
                logger.warning('[Scheduler] on_start callback error for %s: %s',
                               spec.id, e, exc_info=True)

        # Observers may write storage or deliver Stop; recheck durable authority
        # before the worker receives permission to issue its first request/tool.
        if self._before_admission is not None:
            self._before_admission()
        with self._lock:
            worker_start = self._worker_start.get(id(spec))
        if worker_start is not None:
            worker_start()

    def _run_one(self, spec: SubTaskSpec):
        """Execute one agent with auto-retry.  Runs in pool thread."""
        if self._discard_refused_preparation(spec):
            return
        retry_ceiling = swarm_max_retries()
        if spec.max_retries is None:
            requested_retries = self._default_retries
        else:
            try:
                requested_retries = int(spec.max_retries)
            except (TypeError, ValueError, OverflowError):
                requested_retries = self._default_retries
        effective_retries = max(
            0, min(retry_ceiling, requested_retries))
        result: SubAgentResult | None = None
        t0 = time.monotonic()

        logger.debug('[Scheduler] _run_one START agent=%s role=%s objective=%.80s retries=%d',
                      spec.id, spec.role, spec.objective, effective_retries)

        # Seed the liveness record the moment the agent is handed a thread, so
        # a swarm is never judged "silent" during the window between launch and
        # the agent's first token.
        self._beacon.touch(spec.id, 'agent_start')

        for attempt in range(1 + effective_retries):
            if self._abort_check():
                logger.warning('[Scheduler] _run_one ABORT agent=%s (abort flag)', spec.id)
                if result is None:
                    result = SubAgentResult(error_message='Aborted')
                result.status = SubAgentStatus.CANCELLED.value
                break

            logger.debug('[Scheduler] agent=%s attempt %d/%d', spec.id, attempt + 1, 1 + effective_retries)
            try:
                agent = self._factory(spec)

                invocation_owned = getattr(agent, 'retry_owner', None) == 'invocation'
                if invocation_owned:
                    # Agent retries belong to the common pipeline; recreating
                    # its carrier here would discard receipts and repeat effects.
                    effective_retries = 0

                with self._lock:
                    dependency_evidence = self._inject_deps_locked(spec)
                if dependency_evidence:
                    from lib.tasks_pkg.context_composer import append_injection
                    messages = getattr(agent, 'messages', None)
                    if messages is None:
                        messages = agent.messages = []
                    if not any(m.get('_contextInjectionId') == 'worker_dependencies'
                               and m.get('content') == dependency_evidence
                               for m in messages if isinstance(m, dict)):
                        append_injection(messages, 'worker_dependencies', dependency_evidence,
                                         task=getattr(agent, 'context_task', None))
                # Bind execution progress to this child's beacon. Accounting
                # enters immediately; cancellation still fences publication.
                with thread_progress_sink(self._beacon, spec.id):
                    if self._rate_limiter:
                        result = self._rate_limiter.run_agent(
                            agent,
                            abort_check=self._abort_check,
                            on_admitted=lambda: self._mark_admitted(spec),
                        )
                    else:
                        if self._abort_check():
                            raise AbortedError('swarm execution cancelled before start')
                        self._mark_admitted(spec)
                        if self._abort_check():
                            raise AbortedError('swarm execution cancelled during start publication')
                        result = agent.run()

                if invocation_owned:
                    break

                if result.status == SubAgentStatus.COMPLETED.value:
                    result.retry_count = attempt
                    elapsed = time.monotonic() - t0
                    logger.debug('[Scheduler] _run_one DONE agent=%s status=COMPLETED '
                                 'attempt=%d elapsed=%.1fs answer_len=%d',
                                 spec.id, attempt + 1, elapsed,
                                 len(result.final_answer or ''))
                    break  # success

                if result.status == SubAgentStatus.CANCELLED.value or self._abort_check():
                    result.status = SubAgentStatus.CANCELLED.value
                    result.retry_count = attempt
                    break  # Retain this attempt's partial answer, rounds and usage.

                # Failed — prepare for retry
                logger.warning('[Scheduler] agent=%s attempt %d FAILED status=%s err=%s',
                               spec.id, attempt + 1, result.status,
                               (result.error_message or '')[:200])
                if attempt < effective_retries:
                    # The previous permit is released; a fresh attempt must
                    # earn admission again before any running projection.
                    with self._lock:
                        self._started_at.pop(spec.id, None)
                    if self._on_retry:
                        try:
                            self._on_retry(spec, attempt + 1, result.error_message)
                        except Exception as e:
                            logger.warning('[Scheduler] on_retry callback error for %s: %s', spec.id, e, exc_info=True)
                    spec.context += (
                        f'\n\nPrevious attempt failed with: '
                        f'{result.error_message}\n'
                        f'Please try a different approach.'
                    )
                else:
                    result.retry_count = attempt

            except Exception as exc:
                if self._discard_refused_preparation(spec):
                    return
                err_msg = f'{type(exc).__name__}: {exc}'
                if isinstance(exc, AbortedError):
                    # Cancellation is terminal and must NOT be retried: the
                    result = SubAgentResult(
                        status=SubAgentStatus.CANCELLED.value,
                        error_message=err_msg,
                    )
                    break
                logger.error(
                    '[StreamingScheduler] Agent %s exception '
                    '(attempt %d): %s', spec.id, attempt + 1, err_msg, exc_info=True)
                result = SubAgentResult(
                    status=SubAgentStatus.FAILED.value,
                    error_message=err_msg,
                )
                if attempt < effective_retries:
                    # The previous permit is released; a fresh attempt must
                    # earn admission again before any running projection.
                    with self._lock:
                        self._started_at.pop(spec.id, None)
                    if self._on_retry:
                        try:
                            self._on_retry(spec, attempt + 1, err_msg)
                        except Exception as e:
                            logger.warning('[Scheduler] on_retry callback error for %s: %s', spec.id, e, exc_info=True)
                    spec.context += (
                        f'\n\nPrevious attempt failed with: {err_msg}\n'
                        f'Please try a different approach.'
                    )
                else:
                    result.retry_count = attempt

            if attempt >= effective_retries:
                break

        # Publish the completion callback BEFORE removing this id from
        elapsed_total = time.monotonic() - t0
        logger.debug('[Scheduler] _run_one FINISHED agent=%s final_status=%s elapsed=%.1fs',
                      spec.id, result.status if result else 'None', elapsed_total)
        self._submit_ready(self._record_completion(spec, result))

    def _record_completion(self, spec, result):
        """Publish callback before atomic result/idle visibility; reserve dependents."""
        if self._discard_refused_preparation(spec, settling=True):
            return []
        if self._on_complete:
            try:
                self._on_complete(spec, result)
            except Exception as e:
                logger.warning('[Scheduler] on_complete callback error for %s: %s',
                               spec.id, e, exc_info=True)

        # Record completion — put into queue INSIDE lock so that
        # iter_completions cannot see _running==0 before the item
        # is actually in the queue.
        with self._lock:
            self._completed[spec.id] = (spec, result)
            self._release_dependents_locked(spec.id)
            self._all_results.append((spec, result))
            self._results_queue.put((spec, result))
            self._running.pop(spec.id, None)
            # The agent has settled — its result now carries the authoritative
            # elapsed, so the live start clock is no longer needed (and must
            # not accumulate across a long-lived swarm).
            self._started_at.pop(spec.id, None)
            self._worker_start.pop(id(spec), None)
            self._recovery_submissions.discard(id(spec))
            # Same for the liveness record: a settled agent must not keep the
            # swarm-wide "still producing" verdict alive for its siblings.
            self._beacon.forget(spec.id)
            self._running_drained.notify_all()
            logger.debug('[Scheduler] Queue state after agent=%s: pending=%d running=%d completed=%d',
                         spec.id, len(self._pending),
                         len(self._running), len(self._completed))
            # Reserve dependents atomically with completion. Physical startup
            # follows outside this lock, including failed-submission settlement.
            return self._reserve_ready_locked()


# ═══════════════════════════════════════════════════════════
#  AsyncStreamingScheduler — asyncio wrapper around StreamingScheduler
# ═══════════════════════════════════════════════════════════

class AsyncStreamingScheduler:
    """Async-compatible wrapper around ``StreamingScheduler``."""

    def __init__(self, *,
                 agent_factory: Callable[[SubTaskSpec], SubAgent],
                 rate_limiter: RateLimiter | None = None,
                 max_parallel: int = 8,
                 abort_check: Callable | None = None,
                 default_retries: int = 1,
                 on_agent_complete: Callable | None = None,
                 on_agent_start: Callable | None = None,
                 on_retry: Callable | None = None,
                 progress_beacon: ProgressBeacon | None = None):
        self._sync_scheduler = StreamingScheduler(
            agent_factory=agent_factory,
            rate_limiter=rate_limiter,
            max_parallel=max_parallel,
            abort_check=abort_check,
            default_retries=default_retries,
            on_agent_complete=on_agent_complete,
            on_agent_start=on_agent_start,
            on_retry=on_retry,
            progress_beacon=progress_beacon,
        )

    async def add_specs(self, specs: list[SubTaskSpec], inject_deps: bool = True):
        """Add specs to the underlying scheduler (thread-safe, non-blocking)."""
        import asyncio
        await asyncio.to_thread(self._sync_scheduler.add_specs, specs, inject_deps)

    async def run_until_idle(self, timeout: float | None = None) -> list[tuple[SubTaskSpec, SubAgentResult]]:
        """Block asynchronously until the scheduler is idle."""
        import asyncio
        return await asyncio.to_thread(self._sync_scheduler.run_until_idle, timeout)

    async def iter_completions(self, poll_interval: float = 0.5,
                                timeout: float | None = None):
        """Async generator yielding ``(spec, result)`` as agents complete."""
        import asyncio
        deadline = (time.monotonic() + timeout) if timeout and timeout > 0 else None
        _beacon = self._sync_scheduler._beacon

        while True:
            # Drain and check idle atomically via the sync scheduler
            drained: list[tuple[SubTaskSpec, SubAgentResult]] = []
            with self._sync_scheduler._lock:
                try:
                    while True:
                        drained.append(
                            self._sync_scheduler._results_queue.get_nowait())
                except queue.Empty:
                    logger.debug('[AsyncScheduler] async iter: drained %d results before idle check', len(drained))
                idle = (len(self._sync_scheduler._pending) == 0
                        and len(self._sync_scheduler._running) == 0)

            for item in drained:
                yield item

            if idle and not drained:
                return
            if idle and drained:
                continue

            if not _beacon.is_making_progress():
                logger.warning(
                    '[AsyncScheduler] swarm stalled — no activity for %.0fs '
                    '(stall_at=%.0fs)', _beacon.seconds_since_activity(),
                    _beacon.stall_timeout)
                return

            if deadline is not None:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    return
                wait_for = min(remaining, poll_interval)
            else:
                wait_for = poll_interval

            # Non-blocking wait: sleep briefly then try queue
            try:
                item = await asyncio.to_thread(
                    self._sync_scheduler._results_queue.get,
                    timeout=wait_for,
                )
                yield item
            except queue.Empty:
                if self._sync_scheduler._abort_check():
                    return

    async def cancel_pending(self) -> list[SubTaskSpec]:
        """Cancel pending specs asynchronously."""
        import asyncio
        return await asyncio.to_thread(self._sync_scheduler.cancel_pending)

    @property
    def is_idle(self) -> bool:
        return self._sync_scheduler.is_idle

    @property
    def all_results(self) -> list[tuple[SubTaskSpec, SubAgentResult]]:
        return self._sync_scheduler.all_results

    @property
    def completed_count(self) -> int:
        return self._sync_scheduler.completed_count

    @property
    def pending_count(self) -> int:
        return self._sync_scheduler.pending_count

    @property
    def running_count(self) -> int:
        return self._sync_scheduler.running_count

    def started_at_map(self) -> dict[str, float]:
        """Pass-through to the wrapped scheduler (plain dict read, no I/O)."""
        return self._sync_scheduler.started_at_map()

    def shutdown(self):
        """Shutdown the underlying thread pool."""
        self._sync_scheduler.shutdown()
