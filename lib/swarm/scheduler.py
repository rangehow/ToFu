"""lib/swarm/scheduler.py — DAG-based streaming agent schedulers (Rust DAG + retry reducer)."""

from collections import deque
from collections.abc import Callable, Generator
import queue
import threading
import time

from lib.agent_core.worker_executor import RecoverableAgentExecutor
from lib.llm.llm_errors import AbortedError
from lib.log import get_logger
from lib.swarm._rust_bridge import daemon_epoch as _daemon_epoch, defer_drop as _defer_drop, op as _rust_op
from lib.swarm.agent import SubAgent
from lib.swarm.liveness import ProgressBeacon, thread_progress_sink
from lib.swarm.protocol import SubAgentResult, SubAgentStatus, SubTaskSpec
from lib.swarm.rate_limiter import RateLimiter
from lib.swarm.resource_policy import swarm_max_parallel, swarm_max_retries

logger = get_logger(__name__)
_dag_rust = _rust_op("dag")
_orch_rust = _rust_op("orchestrator")


class SwarmExecutorHandoffError(RuntimeError):
    """At least one accepted reservation was refused by the executor."""


class StreamingScheduler:
    """Dependency-aware streaming agent scheduler."""

    def __init__(
        self, *, agent_factory: Callable[[SubTaskSpec], SubAgent],
        rate_limiter: RateLimiter | None = None, max_parallel: int = 8,
        abort_check: Callable | None = None, default_retries: int = 1,
        on_agent_complete: Callable | None = None, on_agent_start: Callable | None = None,
        on_retry: Callable | None = None, progress_beacon: ProgressBeacon | None = None,
        max_total_agents: int | None = None, before_admission: Callable[[], None] | None = None,
    ):
        self._factory, self._rate_limiter = agent_factory, rate_limiter
        self._abort_check = abort_check or (lambda: False)
        lim = _orch_rust(
            "normalize_master_limits",
            max_parallel=max_parallel if isinstance(max_parallel, (int, float, str, bool)) else None,
            max_retries=default_retries if isinstance(default_retries, (int, float, str, bool)) else None,
            parallel_ceiling=int(swarm_max_parallel()), retry_ceiling=int(swarm_max_retries()),
        )
        self.max_parallel, self._default_retries = int(lim["max_parallel"]), int(lim["max_retries"])
        self._on_complete, self._on_start = on_agent_complete, on_agent_start
        self._before_admission, self._on_retry = before_admission, on_retry
        self._beacon = progress_beacon or ProgressBeacon()
        self.max_total_agents = 0
        self._pool = RecoverableAgentExecutor(
            max_workers=self.max_parallel, queue_capacity=0,
            max_abandoned_workers=max(1, self.max_parallel),
            thread_name_prefix='swarm-stream', metric_pool='swarm',
        )
        self._lock, self._wave_lock = threading.Lock(), threading.Lock()
        self._closing = False
        self._worker_start: dict[int, Callable] = {}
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
        self._results_queue: queue.Queue = queue.Queue(maxsize=self.max_total_agents)

    def __del__(self, _defer=_defer_drop):
        handle = getattr(self, "_dag_handle", None)
        if handle is not None and _defer is not None:
            _defer("dag", {"action": "drop", "handle": handle}, self._dag_epoch)

    def add_specs(self, specs: list[SubTaskSpec], inject_deps: bool = True, *,
                  before_enqueue=None, preserve_on_submit_refusal=False) -> list[SubTaskSpec]:
        from lib.swarm.planner import AgentDependencyCycleError, resolve_execution_order
        try:
            resolve_execution_order(specs)
        except AgentDependencyCycleError as e:
            raise AgentDependencyCycleError(f'Cannot add specs: {e}') from e
        with self._wave_lock:
            if self._closing:
                raise AbortedError('Swarm scheduler has closed wave admission')
            return self._accept_specs(specs, before_enqueue, preserve_on_submit_refusal)

    def _accept_specs(self, specs, before_enqueue, preserve_on_submit_refusal):
        with self._lock:
            existing = [
                {"id": sid, "objective": done_spec.objective}
                for sid, (done_spec, _) in self._completed.items()
            ] + [{"id": s.id, "objective": s.objective} for s in self._pending.values()] + [
                {"id": sid, "objective": getattr(rs, "objective", "")}
                for sid, rs in self._running.items()
            ]
            dedup = _dag_rust(
                "dedup_specs",
                candidates=[{"id": s.id, "objective": s.objective,
                             "retained_agent_id": s.retained_agent_id or "",
                             "depends_on": list(s.depends_on or [])} for s in specs],
                existing=existing, has_before_enqueue=before_enqueue is not None,
            )
            deduped_specs = [specs[idx] for idx in dedup["accepted_indices"]]
            if not deduped_specs:
                return []
            specs = deduped_specs

        worker_start = before_enqueue(specs) if before_enqueue is not None else None
        with self._lock:
            if before_enqueue is not None and self._abort_check():
                raise AbortedError('Swarm stopped before enqueue')
            if self._completed:
                _dag_rust("preload_completed", handle=self._dag_handle, ids=list(self._completed))
            for spec in specs:
                if preserve_on_submit_refusal:
                    self._recovery_submissions.add(id(spec))
                if worker_start is not None:
                    self._worker_start[id(spec)] = worker_start
                self._enqueue_locked(spec)
            ready = self._reserve_ready_locked()
        refused = self._submit_ready(ready, preserve_on_refusal=preserve_on_submit_refusal)
        if ((refused and worker_start is not None)
                or (preserve_on_submit_refusal and (refused or self._recovery_submission_refused))):
            raise SwarmExecutorHandoffError('Swarm executor refused an accepted handoff')
        return list(specs)

    def _drain_queue_nowait(self) -> list[tuple[SubTaskSpec, SubAgentResult]]:
        drained = []
        while True:
            try:
                drained.append(self._results_queue.get_nowait())
            except queue.Empty:
                return drained

    def run_until_idle(self, timeout: float | None = None) -> list[tuple[SubTaskSpec, SubAgentResult]]:
        batch: list[tuple[SubTaskSpec, SubAgentResult]] = []
        deadline = (time.monotonic() + timeout) if timeout and timeout > 0 else None
        while True:
            with self._lock:
                if not self._pending and not self._running:
                    break
            if not self._beacon.is_making_progress():
                break
            wait_for = 2.0
            if deadline is not None:
                rem = deadline - time.monotonic()
                if rem <= 0:
                    break
                wait_for = min(rem, 2.0)
            try:
                batch.append(self._results_queue.get(timeout=wait_for))
            except queue.Empty:
                if self._abort_check():
                    break
        batch.extend(self._drain_queue_nowait())
        return batch

    @property
    def is_idle(self) -> bool:
        with self._lock:
            return not self._pending and not self._running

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
        with self._lock:
            return dict(self._started_at)

    def iter_completions(self, poll_interval: float = 0.5, timeout: float | None = None) -> Generator:
        deadline = (time.monotonic() + timeout) if timeout and timeout > 0 else None
        while True:
            with self._lock:
                drained = self._drain_queue_nowait()
                idle = not self._pending and not self._running
                refused = self._recovery_submission_refused
            for item in drained:
                yield item
            if refused:
                raise SwarmExecutorHandoffError('Swarm executor refused an accepted handoff')
            if idle and not drained:
                with self._wave_lock, self._lock:
                    if self._recovery_submission_refused:
                        continue
                    if not self._pending and not self._running and self._results_queue.empty():
                        self._closing = True
                        return
                continue
            if idle and drained:
                continue
            if not self._beacon.is_making_progress():
                return
            wait_for = poll_interval
            if deadline is not None:
                rem = deadline - time.monotonic()
                if rem <= 0:
                    return
                wait_for = min(rem, poll_interval)
            with self._running_drained:
                changed = self._running_drained.wait_for(
                    lambda: self._recovery_submission_refused or not self._results_queue.empty(),
                    timeout=wait_for)
            if not changed and self._abort_check():
                return

    def cancel_pending_spec(self, spec_id: str) -> bool:
        with self._lock:
            seq = _dag_rust("cancel_pending_spec", handle=self._dag_handle, spec_id=spec_id)["seq"]
            if seq is None or seq not in self._pending:
                return False
            spec = self._pending.pop(seq)
        self._submit_ready(self._record_completion(spec, SubAgentResult(status=SubAgentStatus.CANCELLED.value)))
        return True

    def cancel_pending(self) -> list[SubTaskSpec]:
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
        with self._wave_lock:
            self._closing = True
        if not wait:
            self._pool.shutdown(wait=False)
            return
        self.wait_for_worker_quiescence(timeout=max(0.0, timeout))
        self._pool.shutdown(wait=require_quiescence)

    def _enqueue_locked(self, spec: SubTaskSpec) -> None:
        seq = _dag_rust("enqueue", handle=self._dag_handle, spec_id=spec.id,
                        depends_on=list(spec.depends_on or []))["seq"]
        self._pending[seq] = spec

    def _release_dependents_locked(self, completed_id: str) -> None:
        _dag_rust("release_dependents", handle=self._dag_handle, spec_id=completed_id)

    def _inject_deps_locked(self, spec: SubTaskSpec):
        if not spec.depends_on:
            return None
        completed = {
            dep_id: {"id": dep_id, "role": ds.role, "objective": ds.objective, "status": dr.status,
                     "error_message": dr.error_message or "", "final_answer": dr.final_answer or ""}
            for dep_id in spec.depends_on if dep_id in self._completed
            for ds, dr in (self._completed[dep_id],)
        }
        return _dag_rust("format_dependency_evidence", depends_on=list(spec.depends_on), completed=completed)

    def _reserve_ready_locked(self):
        if self._abort_check() or self._recovery_submission_refused:
            return []
        launched = []
        for seq, _sid in _dag_rust("reserve_ready", handle=self._dag_handle)["ready"]:
            spec = self._pending.pop(seq, None)
            if spec is not None:
                self._running[spec.id] = spec
                launched.append(spec)
        return launched

    def _submit_ready(self, ready, *, preserve_on_refusal=False):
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
                    with self._lock:
                        self._recovery_submission_refused = True
                        self._drop_unsubmitted_locked((spec, *pending))
                    break
                res = SubAgentResult(status=SubAgentStatus.FAILED.value, error_message=f'{type(exc).__name__}: {exc}')
                pending.extend(self._record_completion(spec, res))
        return refused

    def _drop_unsubmitted_locked(self, specs):
        if specs:
            _dag_rust("drop_running", handle=self._dag_handle, spec_ids=[s.id for s in specs])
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
        self._claim_recovery_entry(spec)
        if self._before_admission is not None:
            self._before_admission()
        with self._lock:
            self._started_at.setdefault(spec.id, time.time())
        if self._on_start:
            try:
                self._on_start(spec)
            except Exception as e:
                logger.warning('[Scheduler] on_start callback error for %s: %s', spec.id, e, exc_info=True)
        if self._before_admission is not None:
            self._before_admission()
        with self._lock:
            worker_start = self._worker_start.get(id(spec))
        if worker_start is not None:
            worker_start()

    def _run_one(self, spec: SubTaskSpec):
        if self._discard_refused_preparation(spec):
            return
        retry_ceiling = int(swarm_max_retries())
        req_r = self._default_retries if spec.max_retries is None else spec.max_retries
        effective_retries = int(_orch_rust(
            "normalize_master_limits", max_parallel=1,
            max_retries=req_r if isinstance(req_r, (int, float, str, bool)) else self._default_retries,
            parallel_ceiling=1, retry_ceiling=retry_ceiling,
        )["max_retries"])
        result: SubAgentResult | None = None
        self._beacon.touch(spec.id, 'agent_start')

        for attempt in range(1 + effective_retries):
            if self._abort_check():
                result = result or SubAgentResult(error_message='Aborted')
                result.status = SubAgentStatus.CANCELLED.value
                break
            invocation_owned = False
            is_aborted_exc = False
            try:
                agent = self._factory(spec)
                invocation_owned = getattr(agent, 'retry_owner', None) == 'invocation'
                if invocation_owned:
                    effective_retries = 0
                with self._lock:
                    dep_ev = self._inject_deps_locked(spec)
                if dep_ev:
                    from lib.tasks_pkg.context_composer import append_injection
                    msgs = getattr(agent, 'messages', None)
                    if msgs is None:
                        msgs = agent.messages = []
                    if not any(m.get('_contextInjectionId') == 'worker_dependencies' and m.get('content') == dep_ev
                               for m in msgs if isinstance(m, dict)):
                        append_injection(msgs, 'worker_dependencies', dep_ev, task=getattr(agent, 'context_task', None))
                with thread_progress_sink(self._beacon, spec.id):
                    if self._rate_limiter:
                        result = self._rate_limiter.run_agent(
                            agent, abort_check=self._abort_check, on_admitted=lambda: self._mark_admitted(spec))
                    else:
                        if self._abort_check():
                            raise AbortedError('swarm execution cancelled before start')
                        self._mark_admitted(spec)
                        if self._abort_check():
                            raise AbortedError('swarm execution cancelled during start publication')
                        result = agent.run()
            except Exception as exc:
                if self._discard_refused_preparation(spec):
                    return
                is_aborted_exc = isinstance(exc, AbortedError)
                err_msg = f'{type(exc).__name__}: {exc}'
                if not is_aborted_exc:
                    logger.error('[StreamingScheduler] Agent %s exception (attempt %d): %s',
                                 spec.id, attempt + 1, err_msg, exc_info=True)
                result = SubAgentResult(
                    status=SubAgentStatus.CANCELLED.value if is_aborted_exc else SubAgentStatus.FAILED.value,
                    error_message=err_msg)
            step = _orch_rust(
                "plan_run_one_step", attempt=attempt, effective_retries=effective_retries,
                invocation_owned=invocation_owned, status=str(result.status or ""),
                error_message=str(result.error_message or ""),
                aborted=bool(self._abort_check()), is_aborted_exc=is_aborted_exc,
            )
            result.status = step["status"]
            if step["retry_count"] is not None:
                result.retry_count = int(step["retry_count"])
            if step["action"] == "retry":
                with self._lock:
                    self._started_at.pop(spec.id, None)
                if self._on_retry:
                    try:
                        self._on_retry(spec, attempt + 1, step["error_message"])
                    except Exception as e:
                        logger.warning('[Scheduler] on_retry callback error for %s: %s', spec.id, e, exc_info=True)
                spec.context += step["retry_context"]
                continue
            break

        self._submit_ready(self._record_completion(spec, result))

    def _record_completion(self, spec, result):
        if self._discard_refused_preparation(spec, settling=True):
            return []
        if self._on_complete:
            try:
                self._on_complete(spec, result)
            except Exception as e:
                logger.warning('[Scheduler] on_complete callback error for %s: %s', spec.id, e, exc_info=True)
        with self._lock:
            self._completed[spec.id] = (spec, result)
            self._release_dependents_locked(spec.id)
            self._all_results.append((spec, result))
            self._results_queue.put((spec, result))
            self._running.pop(spec.id, None)
            self._started_at.pop(spec.id, None)
            self._worker_start.pop(id(spec), None)
            self._recovery_submissions.discard(id(spec))
            self._beacon.forget(spec.id)
            self._running_drained.notify_all()
            return self._reserve_ready_locked()


class AsyncStreamingScheduler:
    """Async-compatible wrapper around ``StreamingScheduler``."""

    def __init__(
        self, *, agent_factory: Callable[[SubTaskSpec], SubAgent],
        rate_limiter: RateLimiter | None = None, max_parallel: int = 8,
        abort_check: Callable | None = None, default_retries: int = 1,
        on_agent_complete: Callable | None = None, on_agent_start: Callable | None = None,
        on_retry: Callable | None = None, progress_beacon: ProgressBeacon | None = None,
        max_total_agents: int | None = None,
    ):
        self._sync_scheduler = StreamingScheduler(
            agent_factory=agent_factory, rate_limiter=rate_limiter, max_parallel=max_parallel,
            abort_check=abort_check, default_retries=default_retries, on_agent_complete=on_agent_complete,
            on_agent_start=on_agent_start, on_retry=on_retry, progress_beacon=progress_beacon,
            max_total_agents=max_total_agents,
        )

    async def add_specs(self, specs: list[SubTaskSpec], inject_deps: bool = True):
        import asyncio
        await asyncio.to_thread(self._sync_scheduler.add_specs, specs, inject_deps)

    async def run_until_idle(self, timeout: float | None = None) -> list[tuple[SubTaskSpec, SubAgentResult]]:
        import asyncio
        return await asyncio.to_thread(self._sync_scheduler.run_until_idle, timeout)

    async def iter_completions(self, poll_interval: float = 0.5, timeout: float | None = None):
        import asyncio
        deadline = (time.monotonic() + timeout) if timeout and timeout > 0 else None
        sched = self._sync_scheduler
        while True:
            with sched._lock:
                drained = sched._drain_queue_nowait()
                idle = not sched._pending and not sched._running
            for item in drained:
                yield item
            if idle and not drained:
                return
            if idle and drained:
                continue
            if not sched._beacon.is_making_progress():
                return
            wait_for = poll_interval
            if deadline is not None:
                rem = deadline - time.monotonic()
                if rem <= 0:
                    return
                wait_for = min(rem, poll_interval)
            try:
                yield await asyncio.to_thread(sched._results_queue.get, timeout=wait_for)
            except queue.Empty:
                if sched._abort_check():
                    return

    async def cancel_pending(self) -> list[SubTaskSpec]:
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
        return self._sync_scheduler.started_at_map()

    def shutdown(self):
        self._sync_scheduler.shutdown()
