"""Unified background task runtime (Rust-backed retention, eviction, and policy)."""

import asyncio
from contextlib import contextmanager, nullcontext
from copy import deepcopy
from dataclasses import dataclass
import json
import threading
import time
from typing import Any, Callable, Optional

from lib.agent_core import _rust_bridge, task_abort_signal
from lib.agent_core.abort_signal import AbortSignal
from lib.agent_core.execution_clock import ExecutionClock, stamp_execution_clock
from lib.agent_core.execution_session import ExecutionPhase, ExecutionSession, execution_session_for_task
from lib.agent_core.publication import check_publication, publication_commit
from lib.agent_core.task_runtime_policy import resolve_task_runtime_retention_budget
from lib.identity import PrincipalContext, require_user_id
from lib.ids import short_id
from lib.log import get_logger, req_id, set_log_context, set_req_id, task_log_tag
from lib.task_replay.task_replay import (
    TASK_REPLAY_EVENT_SEQUENCE_FIELD,
    TASK_REPLAY_EVENT_TYPE_FIELD,
    TASK_REPLAY_TERMINAL_STATUSES,
    missing_replay_page,
    task_memory_replay_page,
    task_terminal_event_type,
)

logger = get_logger(__name__)

try:
    import orjson as _orjson
except ImportError:  # pragma: no cover - minimal embedded installations
    _orjson = None

_TASK_RUNTIME_RETENTION_BUDGET = resolve_task_runtime_retention_budget()
_STALE_ATTEMPT_REJECTION_SUFFIX = 'event rejected: attempt is stale or no longer current'
_RELEASED_VALUE_TYPES = (str, int, float, bool, bytes, type(None))
_RUNTIME_OWNED_TASK_FIELDS = frozenset({
    'id', '_userId', '_principalContext', '_requestId', '_executionSession',
    '_executionTerminalizing', '_activeWorkerCount', '_workerFinishedAt', 'kind',
    'status', 'artifact_quality', 'events', '_eventBaseSeq', '_eventNextSeq',
    '_eventRetainedBytes', '_eventRetainedSizes', '_eventOversizeWarned',
    'events_lock', 'abort_event', 'result', 'error', 'created_at', 'updated_at',
    'finished_at', 'meta',
})


@dataclass(frozen=True)
class TaskCompletion:
    """Result and presentation fields produced by an owned completion commit."""

    result: Any
    terminal_event_fields: dict


def _persistence_failure_detail(exc: BaseException) -> str:
    """Render the classified storage-error surface via pure-Rust."""
    code = getattr(exc, 'code', None)
    op_id = getattr(exc, 'operation_id', None)
    return str(_rust_bridge.call(
        'task_runtime_persistence_failure_detail',
        {
            'exc_type': type(exc).__name__, 'exc_str': str(exc),
            'code': code if isinstance(code, str) else None,
            'retryable': getattr(exc, 'retryable', None),
            'retry_after_ms': getattr(exc, 'retry_after_ms', None),
            'operation_id': op_id if isinstance(op_id, str) else None,
        },
        sanitize=True, nonjson_as_null=True,
    ))


def cleanup_stale_task_runtimes() -> int:
    """Expire terminal records of every registered runtime past its TTL."""
    return sum(runtime.cleanup_stale() for runtime in task_abort_signal.registered_runtimes())


def _terminal_reclaimable(task: dict) -> bool:
    """Only settled carriers with no entered callback or durability debt expire (Rust-backed)."""
    return bool(_rust_bridge.call(
        'task_runtime_terminal_reclaimable',
        {
            'status': str(task.get('status') or ''),
            'terminal_statuses': list(TASK_REPLAY_TERMINAL_STATUSES),
            'execution_terminalizing': bool(task.get('_executionTerminalizing')),
            'finalize_started_at': bool(task.get('_finalize_started_at')),
            'terminal_persistence_pending': bool(task.get('_terminalPersistencePending')),
            'exit_receipt_pending': bool(task.get('_exitReceiptPending')),
            'active_worker_count': int(task.get('_activeWorkerCount') or 0),
        },
    ))


def _retained_since(task: dict) -> float:
    """Start normal replay retention after the last actual producer exits (Rust-backed)."""
    return float(_rust_bridge.call(
        'task_runtime_retained_since',
        {
            'finished_at': float(task.get('finished_at') or 0.0),
            'created_at': float(task.get('created_at') or 0.0),
            'worker_finished_at': float(task.get('_workerFinishedAt') or 0.0),
        },
    ))


def _release_evicted(tasks: list[dict]) -> None:
    """Drop non-scalar references on evicted settled carriers not registered elsewhere."""
    if not tasks:
        return
    runtimes = task_abort_signal.registered_runtimes()
    for task in tasks:
        task_id = str(task.get('id') or '')
        if task.get('_eventDeliveryPending') or any(rt.get(task_id) is task for rt in runtimes):
            continue
        for key in [k for k, v in task.items() if not isinstance(v, _RELEASED_VALUE_TYPES)]:
            task.pop(key, None)


def _make_envelope(error, *, context: str, source: str) -> Optional[dict]:
    from lib.error_envelope import normalize_envelope
    return normalize_envelope(error, context=context, source=source)


def _epoch_ms(seconds) -> Optional[int]:
    """Convert internal epoch-seconds to wire epoch-milliseconds via Rust."""
    res = _rust_bridge.call('task_runtime_epoch_ms', {'seconds': seconds}, sanitize=True, nonjson_as_null=True)
    return int(res) if res is not None else None


def _serialized_event_bytes(event: dict) -> int:
    if _orjson is not None:
        try:
            return len(_orjson.dumps(event))
        except (TypeError, ValueError, OverflowError, RecursionError):
            pass
    return len(json.dumps(event, ensure_ascii=False, separators=(',', ':')).encode('utf-8'))


def _bounded_runtime_limit(value: Optional[int], policy_limit: int) -> int:
    """Let a composition lower, but never widen, a process policy limit via Rust."""
    return int(_rust_bridge.call(
        'task_runtime_bounded_limit',
        {'value': value, 'policy_limit': int(policy_limit)},
        sanitize=True, nonjson_as_null=True,
    ))


def _require_positive_user_id(user_id: Any, method_name: str) -> int:
    return int(_rust_bridge.call(
        'task_runtime_validate_positive_user_id',
        {'user_id': user_id, 'method_name': method_name},
        sanitize=True,
    ))


class TaskRuntime:
    """Per-kind thread-safe task registry with unified lifecycle, polling, and push."""

    def __init__(
        self, kind: str, *, ttl: int = 3600, max_tasks: Optional[int] = None,
        max_events: Optional[int] = None, max_event_buffer_bytes: Optional[int] = None,
        max_event_bytes: Optional[int] = None, push_channel: Optional[str] = None,
        error_source: str = '', stall_timeout: float = 0,
        terminal_persist: Optional[Callable[[dict, dict], None]] = None,
    ):
        self.kind = kind
        self.terminal_persist = terminal_persist
        self.ttl = ttl
        budget = _TASK_RUNTIME_RETENTION_BUDGET
        self.max_tasks = _bounded_runtime_limit(max_tasks, budget.task_capacity)
        self.max_events = _bounded_runtime_limit(max_events, budget.event_capacity)
        self.max_event_buffer_bytes = _bounded_runtime_limit(max_event_buffer_bytes, budget.replay_byte_capacity)
        self.max_event_bytes = _bounded_runtime_limit(max_event_bytes, budget.event_max_bytes)
        self.stall_timeout = float(stall_timeout or 0)
        self.push_channel = push_channel if push_channel is not None else kind
        self.error_source = error_source or f'task_runtime.{kind}'
        self._tasks: dict[str, dict] = {}
        self._lock = threading.Lock()
        task_abort_signal.register_runtime(self)
        self._bg_tasks: set = set()

    def create(
        self, *, principal: PrincipalContext | None = None, user_id: int | None = None,
        task_id: str = '', meta: Optional[dict] = None, execution_clock=None,
    ) -> dict:
        if principal is None:
            owner_user_id = require_user_id(user_id, context='TaskRuntime.create')
            principal = PrincipalContext.user(subject_id=f'user:{owner_user_id}', owner_user_id=owner_user_id)
        else:
            if not isinstance(principal, PrincipalContext):
                raise TypeError('TaskRuntime.create principal must be PrincipalContext')
            owner_user_id = principal.require_owner(context='TaskRuntime.create')
            if user_id is not None and require_user_id(user_id, context='TaskRuntime.create') != owner_user_id:
                raise ValueError('TaskRuntime.create principal/user_id mismatch')
        if not task_id:
            task_id = short_id(n=12)
        _now = time.time()
        if execution_clock is None:
            execution_clock = ExecutionClock.start(origin_at_ms=int(_now * 1000))
        elif not isinstance(execution_clock, ExecutionClock):
            raise TypeError('TaskRuntime.create execution_clock must be ExecutionClock')
        request_id = req_id()
        task_meta = dict(meta or {})
        task_meta['userId'] = owner_user_id
        if request_id:
            task_meta.setdefault('requestId', request_id)
        task = {
            'id': task_id, '_userId': owner_user_id, '_principalContext': principal.to_payload(),
            'kind': self.kind, 'status': 'pending', 'artifact_quality': None, 'events': [],
            '_eventBaseSeq': 0, '_eventNextSeq': 0, '_eventRetainedBytes': 0, '_eventRetainedSizes': [],
            'events_lock': threading.Lock(), 'abort_event': AbortSignal(), 'result': None, 'error': None,
            'created_at': _now, '_executionClock': execution_clock, 'updated_at': _now, 'finished_at': None,
            'meta': task_meta, '_requestId': request_id,
            '_executionSession': ExecutionSession(
                execution_id=task_id, kind=self.kind, owner_user_id=owner_user_id, request_id=request_id,
            ),
            '_executionTerminalizing': False,
        }
        capacity_evicted, capacity_released, over_capacity = [], [], False
        with self._lock:
            if task_id not in self._tasks and len(self._tasks) >= self.max_tasks:
                candidates = [
                    [str(item.get('id') or ''), _terminal_reclaimable(item), _retained_since(item)]
                    for item in self._tasks.values()
                ]
                plan = _rust_bridge.call(
                    'task_runtime_select_capacity_victims',
                    {'candidates': candidates, 'current_count': len(self._tasks), 'max_tasks': self.max_tasks},
                )
                for victim_id in plan['victims']:
                    victim = self._tasks.pop(victim_id, None)
                    if victim is not None:
                        capacity_evicted.append(victim_id)
                        capacity_released.append(victim)
                over_capacity = bool(plan['over_capacity'])
            self._tasks[task_id] = task
        _release_evicted(capacity_released)
        task_abort_signal.ensure_watcher()
        if capacity_evicted:
            logger.info('[TaskRuntime:%s] capacity cleanup removed %d task(s): %s',
                        self.kind, len(capacity_evicted), ','.join(item[:8] for item in capacity_evicted[:8]))
            try:
                from lib.observability import record_registry_eviction
                record_registry_eviction(self.kind, 'capacity', len(capacity_evicted))
            except Exception as exc:
                logger.debug('[TaskRuntime:%s] capacity metric skipped: %s', self.kind, exc)
        if over_capacity:
            logger.warning('[TaskRuntime:%s] registry over capacity=%d; all retained tasks are active or awaiting durable persistence',
                           self.kind, self.max_tasks)
        logger.debug('[TaskRuntime:%s] created task %s', self.kind, task_log_tag(task_id))
        return task

    def get(self, task_id: str) -> Optional[dict]:
        with self._lock:
            return self._tasks.get(task_id)

    def has_live_carrier(self, task_id: str) -> bool:
        with self._lock:
            task = self._tasks.get(str(task_id or ''))
            return task is not None and not _terminal_reclaimable(task)

    def snapshot(self) -> list[dict]:
        with self._lock:
            return list(self._tasks.values())

    def update_matching(self, *, predicate: Callable[[dict], bool], updater: Callable[[dict], None]) -> list[dict]:
        matched: list[dict] = []
        with self._lock:
            for task in self._tasks.values():
                if predicate(task):
                    updater(task)
                    matched.append(task)
        return matched

    @staticmethod
    def _validate_custom_fields(fields: dict, remove_fields: tuple[str, ...]) -> None:
        _rust_bridge.call(
            'task_runtime_validate_custom_fields',
            {'fields': [str(k) for k in fields], 'remove_fields': [str(k) for k in remove_fields]},
        )

    def mark_running(self, task_id: str, *, fields: Optional[dict] = None) -> bool:
        custom_fields = dict(fields or {})
        self._validate_custom_fields(custom_fields, ())
        with self._lock:
            task = self._tasks.get(task_id)
            if task is None or task.get('status') not in ('pending', 'running') or task.get('_executionTerminalizing'):
                return False
            try:
                session = execution_session_for_task(task)
                if session.is_terminal:
                    return False
                session.mark_dispatch_started()
                if session.is_terminal:
                    return False
            except (RuntimeError, ValueError) as exc:
                logger.error('[TaskRuntime:%s] execution start invariant failed task=%s: %s', self.kind, task_log_tag(task_id), exc)
                return False
            task['status'] = 'running'
            task.update(custom_fields)
            task['updated_at'] = time.time()
        return True

    def update_fields(
        self, task_id: str, *, fields: Optional[dict] = None,
        remove_fields: tuple[str, ...] = (), only_if_status: str | tuple[str, ...] | None = None,
    ) -> bool:
        custom_fields = dict(fields or {})
        removals = tuple(str(f) for f in remove_fields)
        self._validate_custom_fields(custom_fields, removals)
        allowed = None if only_if_status is None else ((only_if_status,) if isinstance(only_if_status, str) else tuple(only_if_status))
        with self._lock:
            task = self._tasks.get(task_id)
            if task is None or (allowed is not None and task.get('status') not in allowed):
                return False
            task.update(custom_fields)
            for field in removals:
                task.pop(field, None)
            task['updated_at'] = time.time()
        return True

    def get_owned(self, task_id: str, *, user_id: int) -> Optional[dict]:
        uid = _require_positive_user_id(user_id, 'get_owned')
        with self._lock:
            task = self._tasks.get(task_id)
            return task if task is not None and int(task.get('_userId') or 0) == uid else None

    def snapshot_owned(self, *, user_id: int) -> list[dict]:
        uid = _require_positive_user_id(user_id, 'snapshot_owned')
        with self._lock:
            return [t for t in self._tasks.values() if int(t.get('_userId') or 0) == uid]

    def task_ids(self) -> frozenset[str]:
        with self._lock:
            return frozenset(self._tasks)

    def task_statuses(self) -> dict[str, str]:
        with self._lock:
            return {tid: str(t.get('status') or '') for tid, t in self._tasks.items()}

    def adopt(self, task: dict) -> bool:
        """Re-register a LIVE task dict that fell out of the registry."""
        task_id = str((task or {}).get('id') or '')
        if not task_id or task.get('kind') not in (None, '', self.kind):
            return False
        owner_user_id = task.get('_userId')
        if isinstance(owner_user_id, bool) or not isinstance(owner_user_id, int) or owner_user_id < 1:
            logger.error('[TaskRuntime:%s] refused ownerless live-task adoption id=%s', self.kind, task_log_tag(task_id))
            return False
        raw_principal = task.get('_principalContext')
        try:
            if raw_principal is None:
                principal = PrincipalContext.user(subject_id=f'user:{owner_user_id}', owner_user_id=owner_user_id)
            else:
                if not isinstance(raw_principal, dict):
                    raise ValueError('principal snapshot must be an object')
                principal = PrincipalContext.from_payload(raw_principal)
                if principal.require_owner(context='TaskRuntime.adopt') != owner_user_id:
                    raise ValueError('principal owner mismatch')
        except (PermissionError, TypeError, ValueError) as exc:
            logger.error('[TaskRuntime:%s] refused invalid-principal adoption id=%s: %s', self.kind, task_log_tag(task_id), exc)
            return False
        legacy_principal = principal.to_payload() if raw_principal is None else None
        now = time.time()
        with self._lock:
            current = self._tasks.get(task_id)
            if (
                (current is not None and current is not task)
                or task.get('status') in TASK_REPLAY_TERMINAL_STATUSES
                or task.get('_discarded_at') or task.get('_executionTerminalizing')
                or task.get('_terminalPersistenceCandidate') is not None or task.get('_terminalPersistencePending')
            ):
                return False
            if current is task:
                return True
            if legacy_principal is not None:
                task['_principalContext'] = legacy_principal
            for k, v in (
                ('kind', self.kind), ('events', []), ('_eventBaseSeq', 0), ('_eventNextSeq', 0),
                ('status', 'running'), ('result', None), ('error', None), ('artifact_quality', None),
                ('_executionTerminalizing', False), ('created_at', now), ('updated_at', now),
                ('finished_at', None), ('meta', {}),
            ):
                task.setdefault(k, v)
            task['_eventRetainedBytes'] = None
            task['_eventRetainedSizes'] = None
            task.setdefault('events_lock', threading.Lock())
            task.setdefault('abort_event', AbortSignal())
            self._tasks[task_id] = task
        logger.warning('[TaskRuntime:%s] re-adopted live task %s (was missing from the registry while still emitting events)',
                       self.kind, task_log_tag(task_id))
        return True

    def list_running(self) -> list[dict]:
        with self._lock:
            return [t for t in self._tasks.values() if t['status'] in ('pending', 'running')]

    def _reconcile_event_retention(self, task: dict, events: list) -> tuple[list[int], int]:
        raw_sizes = task.get('_eventRetainedSizes')
        raw_bytes = task.get('_eventRetainedBytes')
        if isinstance(raw_sizes, list) and len(raw_sizes) == len(events) and isinstance(raw_bytes, int) and raw_bytes >= 0:
            retained_bytes = raw_bytes
        else:
            raw_sizes = []
            for ev in events:
                try:
                    sz = _serialized_event_bytes(ev)
                except (TypeError, ValueError, OverflowError, RecursionError):
                    sz = self.max_event_bytes + 1
                raw_sizes.append(sz)
            retained_bytes = sum(raw_sizes)
            task['_eventRetainedSizes'] = raw_sizes
        task['_eventRetainedBytes'] = retained_bytes
        return raw_sizes, retained_bytes

    def append_event(
        self, task_id: str, event: dict, *, before_push: Optional[Callable[[int], None]] = None,
        deliver_push: bool = True, expected_task: dict | None = None, user_id: int | None = None,
    ) -> Optional[int]:
        check_publication()
        if expected_task is not None:
            if before_push is not None:
                raise ValueError('Owned replay append cannot run a persistence callback')
            user_id = require_user_id(user_id, context='TaskRuntime.append_event')
            task = expected_task
        else:
            if user_id is not None:
                raise ValueError('Owned replay append requires the exact task carrier')
            task = self.get(task_id)
        if not task:
            return None
        event.setdefault('taskId', task_id)
        stamp_execution_clock(task, event)
        request_id = task.get('_requestId') or (task.get('meta') or {}).get('requestId')
        if request_id:
            event.setdefault('requestId', request_id)
        oversized_event_bytes, serialization_error = 0, None
        with task['events_lock'], publication_commit():
            if user_id is None:
                task['updated_at'] = time.time()
            events = task.get('events', [])
            try:
                hinted_next_seq = int(task.get('_eventNextSeq') or 0)
            except (TypeError, ValueError, OverflowError, RecursionError):
                hinted_next_seq = -1
            last_seq = None
            if events:
                try:
                    last_seq = int(events[-1].get(TASK_REPLAY_EVENT_SEQUENCE_FIELD))
                except (AttributeError, TypeError, ValueError, OverflowError):
                    last_seq = None
            try:
                base_seq_val = max(0, int(task.get('_eventBaseSeq', 0)))
            except (TypeError, ValueError, OverflowError):
                base_seq_val = 0
            est_seq = (last_seq + 1) if last_seq is not None else ((base_seq_val + len(events)) if events else max(0, hinted_next_seq))
            event[TASK_REPLAY_EVENT_SEQUENCE_FIELD] = est_seq
            try:
                event_bytes = _serialized_event_bytes(event)
            except (TypeError, ValueError, OverflowError) as exc:
                event_bytes, serialization_error = self.max_event_bytes + 1, exc
            with (self._lock if user_id is not None else nullcontext()):
                if user_id is not None:
                    if self._tasks.get(task_id) is not task or task.get('_userId') != user_id:
                        return None
                    task['updated_at'] = time.time()
                task.setdefault('events', events)
                retained_sizes, _ = self._reconcile_event_retention(task, events)
                win = _rust_bridge.call(
                    'task_runtime_event_window_update',
                    {
                        'existing_len': len(events), 'last_event_seq': last_seq, 'base_seq': base_seq_val,
                        'hinted_next_seq': hinted_next_seq, 'retained_sizes': retained_sizes,
                        'new_event_bytes': event_bytes, 'max_events': self.max_events,
                        'max_event_buffer_bytes': self.max_event_buffer_bytes, 'max_event_bytes': self.max_event_bytes,
                    },
                )
                seq = int(win['seq'])
                event[TASK_REPLAY_EVENT_SEQUENCE_FIELD] = seq
                task['_eventNextSeq'] = int(win['next_seq'])
                trimmed = int(win['trimmed'])
                if win['clear_all']:
                    oversized_event_bytes = event_bytes
                    events.clear()
                    retained_sizes.clear()
                else:
                    events.append(event)
                    retained_sizes.append(event_bytes)
                    if trimmed:
                        del retained_sizes[:trimmed]
                        del events[:trimmed]
                task['_eventRetainedBytes'] = int(win['retained_bytes'])
                if events:
                    try:
                        task['_eventBaseSeq'] = int(events[0].get(TASK_REPLAY_EVENT_SEQUENCE_FIELD, seq + 1 - len(events)))
                    except (AttributeError, TypeError, ValueError):
                        task['_eventBaseSeq'] = seq + 1 - len(events)
                else:
                    task['_eventBaseSeq'] = seq + 1
                if user_id is not None and task.get('status') == 'pending':
                    task['status'] = 'running'
            if oversized_event_bytes and not task.get('_eventOversizeWarned'):
                task['_eventOversizeWarned'] = True
                if serialization_error is not None:
                    logger.warning('[TaskRuntime:%s] unencodable event reset memory replay task=%s seq=%s: %s',
                                   self.kind, task_log_tag(task_id), seq, serialization_error)
                else:
                    logger.warning('[TaskRuntime:%s] event bytes=%d exceed max=%d; reset memory replay task=%s seq=%s',
                                   self.kind, oversized_event_bytes, self.max_event_bytes, task_log_tag(task_id), seq)
        if trimmed:
            try:
                from lib.observability import record_task_event_eviction
                record_task_event_eviction(self.kind, trimmed)
            except Exception as exc:
                logger.debug('[TaskRuntime:%s] event eviction metric skipped: %s', self.kind, exc)
        if user_id is None and task.get('status') == 'pending':
            with self._lock:
                if task.get('status') == 'pending':
                    task['status'] = 'running'
        if before_push is not None:
            check_publication()
            try:
                before_push(seq)
                if '_pushWithheldAt' in task and (task.get('_eventVisibilityCursor') is None or seq < int(task['_eventVisibilityCursor'])):
                    withheld_at = task.pop('_pushWithheldAt', None)
                    withheld_count = int(task.pop('_pushWithheldCount', None) or 0)
                    logger.warning('[TaskRuntime:%s] authoritative persistence recovered task=%s seq=%s after %.1fs (%d frames withheld)',
                                   self.kind, task_log_tag(task_id), seq, time.time() - float(withheld_at or 0.0), withheld_count)
            except Exception as e:
                if type(e).__name__ == 'EventDeliveryCancelled':
                    logger.debug('[TaskRuntime:%s] owner cancelled event task=%s seq=%s', self.kind, task_log_tag(task_id), seq)
                    return seq
                terminal = event.get(TASK_REPLAY_EVENT_TYPE_FIELD) in ('done', 'error', 'aborted', 'interrupted')
                if terminal or bool(event.get('attemptId')):
                    is_stale = type(e).__name__ == 'EventDeliveryRevoked' or str(e).endswith(_STALE_ATTEMPT_REJECTION_SUFFIX)
                    (logger.debug if is_stale else logger.error)(
                        '[TaskRuntime:%s] authoritative persistence failed; withholding push task=%s seq=%s: %s',
                        self.kind, task_log_tag(task_id), seq, _persistence_failure_detail(e),
                    )
                    task['_pushWithheldAt'] = time.time()
                    task['_pushWithheldCount'] = int(task.get('_pushWithheldCount') or 0) + 1
                    return seq
                logger.debug('[TaskRuntime:%s] before_push failed task=%s: %s', self.kind, task_log_tag(task_id), e)
        check_publication()
        if self.push_channel and deliver_push:
            try:
                from lib.agent_core.push import push_event
                push_event(self.push_channel, task_id, event, user_id=user_id if user_id is not None else int(task['_userId']))
            except Exception as e:
                logger.debug('[TaskRuntime:%s] push_event failed task=%s: %s', self.kind, task_log_tag(task_id), e)
        return seq

    def finish(
        self, task_id: str, *, result: Any = None, error: Any = None, error_context: str = '',
        degraded: Optional[bool] = None, degraded_reason: str = '',
        terminal_event_fields: Optional[dict] = None,
        commit_result: Optional[Callable[[], TaskCompletion]] = None, expected_task: Optional[dict] = None,
    ) -> bool:
        envelope = _make_envelope(error, context=error_context or self.kind, source=self.error_source)
        with self._lock:
            task = self._tasks.get(task_id)
            if (
                task is None or (expected_task is not None and task is not expected_task)
                or task.get('status') in TASK_REPLAY_TERMINAL_STATUSES or task.get('_executionTerminalizing')
            ):
                return False
            owner_user_id = task['_userId']
            task['_executionTerminalizing'] = True
            abort_requested = task['abort_event'].is_set()
        try:
            return self._finish_claimed(
                task_id, task, owner_user_id=owner_user_id, result=result, envelope=envelope,
                abort_requested=abort_requested, error_context=error_context, degraded=degraded,
                degraded_reason=degraded_reason, terminal_event_fields=terminal_event_fields,
                commit_result=commit_result,
            )
        finally:
            with self._lock:
                if self._tasks.get(task_id) is not task and not task.get('_discarded_at'):
                    task['_discarded_at'] = time.time()
                task['_executionTerminalizing'] = False

    def _finish_claimed(
        self, task_id, task, *, owner_user_id, result, envelope, abort_requested,
        error_context, degraded, degraded_reason, terminal_event_fields, commit_result=None,
    ):
        requested_outcome = (
            ExecutionPhase.CANCELLED if abort_requested and envelope is None
            else ExecutionPhase.FAILED if envelope else ExecutionPhase.COMPLETED
        )
        completion = None

        def commit():
            nonlocal completion
            if commit_result is None:
                raise TypeError('commit_result must be callable')
            completion = commit_result()
            if not isinstance(completion, TaskCompletion):
                raise TypeError('commit_result must return TaskCompletion')

        completion_callback = (
            commit if commit_result is not None and requested_outcome is ExecutionPhase.COMPLETED
            and task.get('_terminalPersistenceCandidate') is None else None
        )
        try:
            session = execution_session_for_task(task)
        except ValueError:
            session = None
        if session is not None:
            execution_receipt = session.settle(
                requested_outcome, cause=(str((envelope or {}).get('kind') or '') if envelope else ''),
                on_completed=completion_callback,
            )
        else:
            execution_receipt = None
            if completion_callback is not None:
                completion_callback()
        if completion_callback is not None and (execution_receipt is None or execution_receipt.outcome is ExecutionPhase.COMPLETED):
            if completion is None:
                raise RuntimeError('execution already settled without a retained completion')
            result = completion.result
            terminal_event_fields = completion.terminal_event_fields
        settled_cancelled = bool(
            execution_receipt is not None and execution_receipt.outcome in {ExecutionPhase.CANCELLED, ExecutionPhase.TIMED_OUT}
        )
        if execution_receipt is not None and execution_receipt.outcome is ExecutionPhase.FAILED and envelope is None:
            envelope = _make_envelope(
                RuntimeError('execution failed before task terminal publication'),
                context=error_context or self.kind, source=self.error_source,
            )
        with self._lock:
            if self._tasks.get(task_id) is not task or task['status'] in TASK_REPLAY_TERMINAL_STATUSES:
                return False
            pending = task.get('_terminalPersistenceCandidate')
            terminal_persist = self.terminal_persist
            if pending is not None and terminal_persist is None:
                raise RuntimeError('Pending terminal persistence requires its durability port')
            if pending is None:
                final_status = str(_rust_bridge.call(
                    'task_runtime_resolve_terminal_status',
                    {'abort_requested': bool(abort_requested), 'settled_cancelled': bool(settled_cancelled), 'has_envelope': bool(envelope)},
                ))
                quality = ({'degraded': bool(degraded), 'reason': str(degraded_reason or '')}
                           if degraded is not None else task.get('artifact_quality'))
                candidate = {'status': final_status, 'result': result, 'error': envelope,
                             'artifact_quality': quality, 'finished_at': time.time()}
        if terminal_persist is not None:
            if pending is None:
                pending = deepcopy({'state': candidate, 'event_fields': dict(terminal_event_fields or {})})
                with self._lock:
                    task['_terminalPersistenceCandidate'] = pending
            candidate, terminal_event_fields = pending['state'], pending['event_fields']
            try:
                if terminal_persist(task, deepcopy(candidate)) is False:
                    raise RuntimeError('Terminal persistence was not acknowledged')
            except BaseException:
                with self._lock:
                    task['_terminalPersistencePending'] = True
                raise
        with self._lock:
            registered = self._tasks.get(task_id) is task
            if task['status'] in TASK_REPLAY_TERMINAL_STATUSES:
                return False
            if not registered and (pending is None or task.get('_terminalPersistenceCandidate') is not pending):
                return False
            task.update(candidate)
            task.pop('_terminalPersistenceCandidate', None)
            task.pop('_terminalPersistencePending', None)
            if not registered:
                return False
            final_status = candidate['status']
            result, envelope, quality = candidate['result'], candidate['error'], candidate['artifact_quality']
        terminal_event = _rust_bridge.call(
            'task_runtime_build_terminal_event',
            {
                'terminal_event_fields': dict(terminal_event_fields or {}),
                'terminal_event_type': task_terminal_event_type(final_status),
                'final_status': final_status,
                'worker_observation': self._worker_observation(task),
                'envelope': envelope, 'quality': quality, 'result': None,
            },
            sanitize=True, nonjson_as_null=True,
        )
        if result is not None and final_status == 'done':
            terminal_event['result'] = result
        self.append_event(task_id, terminal_event, expected_task=task, user_id=owner_user_id)
        logger.debug('[TaskRuntime:%s] task %s finished: %s%s', self.kind, task_log_tag(task_id), final_status,
                     ' (DEGRADED)' if (quality or {}).get('degraded') else '')
        return True

    def abort(self, task_id: str) -> bool:
        task = self.get(task_id)
        if not task:
            return False
        with self._lock:
            if task['status'] in TASK_REPLAY_TERMINAL_STATUSES or task.get('_executionTerminalizing'):
                return False
            task['abort_event'].set()
        logger.info('[TaskRuntime:%s] abort requested for task %s', self.kind, task_log_tag(task_id))
        return True

    def abort_owned(
        self, task_id: str, *, user_id: int, source: str | None = None,
        expected_task: dict | None = None, reason: str | None = None, reason_detail: str | None = None,
    ) -> bool:
        uid = _require_positive_user_id(user_id, 'abort_owned')
        with self._lock:
            task = self._tasks.get(task_id)
            if (
                task is None or int(task.get('_userId') or 0) != uid
                or (expected_task is not None and task is not expected_task)
                or task['status'] in TASK_REPLAY_TERMINAL_STATUSES or task.get('_executionTerminalizing')
            ):
                return False
            if source is not None:
                if reason and not task.get('aborted') and not task['abort_event'].is_set():
                    task['_abort_reason'] = str(reason)
                    if reason_detail:
                        task['_abortReasonDetail'] = str(reason_detail)
                task['aborted'] = True
                task.setdefault('_abort_timestamp', time.time())
                task.setdefault('_abortSource', str(source or 'unknown'))
            task['abort_event'].set()
        logger.info('[TaskRuntime:%s] owner abort requested for task %s', self.kind, task_log_tag(task_id))
        return True

    def remove_owned(self, task_id: str, *, user_id: int) -> bool:
        uid = _require_positive_user_id(user_id, 'remove_owned')
        with self._lock:
            task = self._tasks.get(task_id)
            if (
                task is None or int(task.get('_userId') or 0) != uid
                or task.get('_executionTerminalizing') or task.get('_finalize_started_at')
                or task.get('_terminalPersistencePending')
            ):
                return False
            try:
                session = execution_session_for_task(task)
            except ValueError:
                session = None
            if session is not None and session.dispatch_started and not session.is_terminal:
                task['abort_event'].set()
                return False
            self._tasks.pop(task_id, None)
        try:
            execution_session_for_task(task).settle(ExecutionPhase.CANCELLED, cause='task_removed')
        except ValueError:
            pass
        logger.info('[TaskRuntime:%s] owner removed task %s', self.kind, task_log_tag(task_id))
        return True

    def discard(self, task_id: str) -> Optional[dict]:
        with self._lock:
            task = self._tasks.get(task_id)
            if (
                task is None or task.get('_executionTerminalizing')
                or task.get('_finalize_started_at') or task.get('_terminalPersistencePending')
            ):
                return None
            self._tasks.pop(task_id, None)
        try:
            execution_session_for_task(task).settle(ExecutionPhase.CANCELLED, cause='task_discarded')
        except ValueError:
            pass
        return task

    def reap_if_stalled(self, task: dict) -> bool:
        if not self.stall_timeout or not task:
            return False
        res = _rust_bridge.call(
            'task_runtime_evaluate_stall_reap',
            {
                'stall_timeout': self.stall_timeout,
                'status': str(task.get('status') or ''),
                'updated_at': float(task.get('updated_at') or 0.0),
                'created_at': float(task.get('created_at') or 0.0),
                'now': time.time(),
                'kind': self.kind,
                'error_source': self.error_source,
            },
        )
        if not res['should_reap']:
            return False
        task_id = task.get('id') or task.get('task_id') or '?'
        logger.warning('[TaskRuntime:%s] task %s stalled (no events for %.0fs > %.0fs) — declaring worker_lost',
                       self.kind, task_log_tag(task_id), float(res['elapsed']), self.stall_timeout)
        return self.finish(task_id, error=res['error'], error_context=res['error_context'])

    def poll(self, task_id: str, cursor: int = 0) -> dict:
        task = self.get(task_id)
        if not task:
            return missing_replay_page(cursor).payload()
        if (self.terminal_persist is not None and task.get('_terminalPersistencePending')
                and task.get('_terminalPersistenceCandidate') is not None):
            try:
                self.finish(task_id, expected_task=task)
            except Exception as exc:
                logger.debug('[TaskRuntime:%s] terminal persistence remains pending: %s',
                             self.kind, _persistence_failure_detail(exc))
        self.reap_if_stalled(task)
        worker_observation = self._worker_observation(task)
        page = task_memory_replay_page(task, cursor)
        terminal = page.done
        try:
            from lib.observability import record_replay
            record_replay('sse', self.kind, len(page.events), reset=page.cursor_reset)
        except Exception as exc:
            logger.debug('[TaskRuntime:%s] replay metric skipped task=%s: %s', self.kind, task_log_tag(task_id), exc)
        request_id = task.get('_requestId') or (task.get('meta') or {}).get('requestId')
        extras = _rust_bridge.call(
            'task_runtime_build_poll_extras',
            {
                'task_id': task_id,
                'worker_observation': worker_observation,
                'created_at': task.get('created_at'),
                'updated_at': task.get('updated_at'),
                'finished_at': task.get('finished_at'),
                'request_id': str(request_id) if request_id else None,
                'terminal': bool(terminal),
                'artifact_quality': task.get('artifact_quality'),
            },
            sanitize=True, nonjson_as_null=True,
        )
        if task.get('model'):
            extras['model'] = task['model']
        if terminal:
            if task['error']:
                extras['error'] = task['error']
            elif task['result'] is not None:
                extras['result'] = task['result']
        return page.payload(extras)

    def retention_stats(self) -> dict[str, int | float]:
        with self._lock:
            tasks = list(self._tasks.values())
        event_count, event_retained_bytes = 0, 0
        for task in tasks:
            lock = task.get('events_lock')
            with (lock if lock is not None else nullcontext()):
                events = task.get('events') or []
                event_count += len(events)
                _, retained_bytes = self._reconcile_event_retention(task, events)
                event_retained_bytes += retained_bytes
        stats = _rust_bridge.call(
            'task_runtime_build_retention_stats',
            {
                'tasks_count': len(tasks), 'max_tasks': self.max_tasks,
                'ttl_seconds': int(self.ttl) if isinstance(self.ttl, int) else 0,
                'event_count': event_count, 'event_retained_bytes': event_retained_bytes,
                'max_events': self.max_events, 'max_event_buffer_bytes': self.max_event_buffer_bytes,
                'max_event_bytes': self.max_event_bytes,
            },
        )
        stats['ttl_seconds'] = self.ttl
        return stats

    def _worker_observation(self, task: dict) -> dict:
        with self._lock:
            if '_activeWorkerCount' not in task:
                return {}
            return {'workerActive': task['_activeWorkerCount'] > 0}

    @contextmanager
    def _observe_worker(self, task: dict | None):
        if task is None:
            yield
            return
        with self._lock:
            task['_activeWorkerCount'] = task.get('_activeWorkerCount', 0) + 1
        try:
            yield
        finally:
            with self._lock:
                task['_activeWorkerCount'] -= 1
                if not task['_activeWorkerCount']:
                    task['_workerFinishedAt'] = time.time()

    def _build_worker_callable(
        self, task_id: str, task: dict | None, fn: Callable, *,
        on_error: Callable[[Exception], None] | None = None, on_entry: Callable[[], None] | None = None,
    ) -> Callable:
        import contextvars
        worker_request_id = str(
            (task.get('_requestId') or (task.get('meta') or {}).get('requestId') or '') if task is not None else ''
        )

        def _run():
            try:
                if on_entry is not None:
                    on_entry()
                if worker_request_id:
                    set_req_id(worker_request_id)
                meta = (task.get('meta') or {}) if task is not None else {}
                set_log_context(
                    task_id=task_id,
                    conversation_id=(meta.get('conversationId') or meta.get('convId') or (task or {}).get('convId') or ''),
                    trace_id=worker_request_id,
                    user_id=meta.get('userId') or (task or {}).get('_userId') or '',
                )
                return fn()
            except Exception as e:
                if on_error is None:
                    raise
                on_error(e)

        def _wrapper():
            _wrapper._tofu_worker_entered = True
            with self._observe_worker(task):
                return contextvars.Context().run(_run)

        _wrapper._tofu_task_id = task_id
        _wrapper._tofu_worker_entered = False
        return _wrapper

    def _queue_wait_observer(self) -> Callable[[], None]:
        queued_at = time.monotonic()

        def observe():
            try:
                from lib.observability import record_task_queue_wait
                record_task_queue_wait(self.kind, max(0.0, time.monotonic() - queued_at))
            except Exception as error:
                logger.debug('[TaskRuntime:%s] queue-wait metric skipped: %s', self.kind, error)

        return observe

    def _finish_worker_crash(self, task_id: str, task: dict | None, error: Exception) -> None:
        logger.error('[TaskRuntime:%s] worker for task %s crashed: %s', self.kind, task_log_tag(task_id), error, exc_info=True)
        if task is not None:
            self.finish(task_id, error=error, expected_task=task, error_context=f'{self.kind}:worker_crash')

    def _fail_worker_start(self, task_id: str, task: dict | None, error: Exception) -> None:
        if task is not None:
            self.finish(task_id, error=error, expected_task=task, error_context=f'{self.kind}:worker_start')
        raise error

    def _runtime_worker(self, task_id: str, task: dict | None, fn: Callable, args, kwargs):
        return self._build_worker_callable(
            task_id, task, lambda: fn(*args, **kwargs),
            on_error=lambda error: self._finish_worker_crash(task_id, task, error),
            on_entry=self._queue_wait_observer(),
        )

    def submit_worker(
        self, task_id: str, submitter: Callable[[str, int, Callable[[], None]], Any], fn: Callable, *args, **kwargs,
    ) -> Any:
        task = self.get(task_id)
        if task is None:
            raise KeyError(f'unknown {self.kind} task: {task_id}')
        owner_user_id = int(task.get('_userId') or 0)
        if owner_user_id <= 0:
            raise ValueError(f'{self.kind} task {task_id} has no positive owner')
        return submitter(task_id, owner_user_id, self._runtime_worker(task_id, task, fn, args, kwargs))

    def run_owned_worker(self, task: dict, fn: Callable):
        return self._build_worker_callable(str(task.get('id') or ''), task, fn)()

    def submit_owned_worker(
        self, task: dict, submitter: Callable, fn: Callable, *, on_error: Callable[[BaseException], None],
    ):
        worker = self._build_worker_callable(str(task.get('id') or ''), task, fn)

        def completed(future):
            if not future.cancelled():
                error = future.exception()
                if error is not None:
                    on_error(error)

        try:
            future = submitter(worker)
        except Exception as error:
            on_error(error)
            return None
        future.add_done_callback(completed)
        return future

    def spawn_owned_worker(
        self, task: dict, fn: Callable, *, on_error: Callable[[Exception], None],
        executor=None, serving_loop=None, on_queued: Callable | None = None, thread_name: str | None = None,
    ) -> None:
        worker = self._build_worker_callable(str(task.get('id') or ''), task, fn, on_error=on_error)
        self._spawn_worker(worker, executor=executor, serving_loop=serving_loop, on_error=on_error,
                           on_queued=on_queued, thread_name=thread_name)

    def spawn(self, task_id: str, fn: Callable, *args, **kwargs) -> None:
        task = self.get(task_id)
        worker = self._runtime_worker(task_id, task, fn, args, kwargs)
        self._spawn_worker(worker, on_error=lambda error: self._fail_worker_start(task_id, task, error))

    def _spawn_worker(
        self, worker: Callable, *, on_error: Callable[[Exception], None],
        executor=None, serving_loop=None, on_queued: Callable | None = None, thread_name: str | None = None,
    ) -> None:
        import contextvars

        async def run_on_loop(loop):
            try:
                execution = loop.run_in_executor(executor, worker)
            except Exception as error:
                on_error(error)
                return
            reporter = None
            try:
                if executor is not None and on_queued is not None:
                    reporter = asyncio.create_task(on_queued())
                await execution
            except Exception as error:
                if worker._tofu_worker_entered:
                    raise
                on_error(error)
            finally:
                if reporter is not None:
                    reporter.cancel()
                    try:
                        await reporter
                    except asyncio.CancelledError:
                        pass
                    except Exception as error:
                        logger.debug('[TaskRuntime:%s] queue observer failed: %s', self.kind, error)

        def track(future):
            self._bg_tasks.add(future)

            def completed(done):
                self._bg_tasks.discard(done)
                if not done.cancelled():
                    error = done.exception()
                    if error is not None:
                        logger.error('[TaskRuntime:%s] background worker %s failed: %s',
                                     self.kind, task_log_tag(worker._tofu_task_id), error,
                                     exc_info=(type(error), error, error.__traceback__))

            future.add_done_callback(completed)

        try:
            loop = asyncio.get_running_loop()
        except RuntimeError:
            loop = None
        if loop and loop.is_running():
            pending = run_on_loop(loop)
            try:
                submitted = contextvars.Context().run(asyncio.ensure_future, pending)
            except Exception as error:
                pending.close()
                on_error(error)
            else:
                track(submitted)
            return
        if serving_loop is not None:
            pending = None
            try:
                if serving_loop.is_running():
                    pending = run_on_loop(serving_loop)
                    submitted = contextvars.Context().run(asyncio.run_coroutine_threadsafe, pending, serving_loop)
                else:
                    submitted = None
            except RuntimeError as error:
                if pending is not None:
                    pending.close()
                logger.warning('[TaskRuntime:%s] serving-loop handoff failed: %s', self.kind, error)
            else:
                if submitted is not None:
                    track(submitted)
                    return
        try:
            threading.Thread(
                target=worker, name=thread_name or f'{self.kind}-{task_log_tag(worker._tofu_task_id)}', daemon=True,
            ).start()
        except Exception as error:
            on_error(error)

    def cleanup_stale(self, max_age: Optional[float] = None) -> int:
        ttl = self.ttl if max_age is None else max_age
        now = time.time()
        released = []
        with self._lock:
            candidates = [[tid, _terminal_reclaimable(t), _retained_since(t)] for tid, t in self._tasks.items()]
            expired = _rust_bridge.call('task_runtime_select_ttl_expired', {'candidates': candidates, 'now': now, 'ttl': float(ttl)})
            for tid in expired:
                removed = self._tasks.pop(tid, None)
                if removed is not None:
                    released.append(removed)
        _release_evicted(released)
        if expired:
            logger.info('[TaskRuntime:%s] cleaned %d stale tasks: %s', self.kind, len(expired), [t[:8] for t in expired[:8]])
            try:
                from lib.observability import record_registry_eviction
                record_registry_eviction(self.kind, 'ttl', len(expired))
            except Exception as exc:
                logger.debug('[TaskRuntime:%s] eviction metric skipped: %s', self.kind, exc)
        return len(expired)

    @property
    def task_count(self) -> int:
        with self._lock:
            return len(self._tasks)

    def stats(self) -> dict:
        with self._lock:
            statuses = [str(t['status']) for t in self._tasks.values()]
        return _rust_bridge.call('task_runtime_stats', {'kind': self.kind, 'statuses': statuses})
