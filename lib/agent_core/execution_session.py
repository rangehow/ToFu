"""One resource-owning lifecycle for server-side execution (Rust-backed FSM)."""

from __future__ import annotations

from dataclasses import dataclass
from enum import Enum
import threading
import time
from typing import Any, Callable
import weakref

from lib.agent_core import _rust_bridge
from lib.log import get_logger

logger = get_logger(__name__)


class ExecutionPhase(str, Enum):
    CREATED = "created"
    ROUTED = "routed"
    RESERVED = "reserved"
    ADMITTED = "admitted"
    DISPATCHING = "dispatching"
    SETTLING = "settling"
    COMPLETED = "completed"
    FAILED = "failed"
    CANCELLED = "cancelled"
    TIMED_OUT = "timed_out"


TERMINAL_EXECUTION_PHASES = frozenset({
    ExecutionPhase.COMPLETED,
    ExecutionPhase.FAILED,
    ExecutionPhase.CANCELLED,
    ExecutionPhase.TIMED_OUT,
})

_PRE_TERMINAL_ORDER = {
    ExecutionPhase.CREATED: 0,
    ExecutionPhase.ROUTED: 1,
    ExecutionPhase.RESERVED: 2,
    ExecutionPhase.ADMITTED: 3,
    ExecutionPhase.DISPATCHING: 4,
    ExecutionPhase.SETTLING: 5,
}
_MAX_RESOURCES_PER_EXECUTION = 16
_ALLOWED_RESOURCE_NAMES = frozenset({
    "admission",
    "billing",
    "model_route",
    "route",
    "tool_environment",
    "repository_scanner",
    "upstream",
})


class ResourceDisposition(str, Enum):
    RELEASED = "released"
    DEFERRED = "deferred"
    FAILED = "failed"


@dataclass(frozen=True)
class ExecutionSettlementContext:
    execution_id: str
    kind: str
    owner_user_id: int
    outcome: ExecutionPhase
    cause: str
    dispatch_started: bool


@dataclass(frozen=True)
class ExecutionTerminalReceipt:
    execution_id: str
    kind: str
    requested_outcome: ExecutionPhase
    outcome: ExecutionPhase
    cause: str
    invariants_satisfied: bool
    resource_dispositions: tuple[tuple[str, ResourceDisposition], ...]
    duration_seconds: float


_active_sessions: weakref.WeakValueDictionary[str, 'ExecutionSession'] = weakref.WeakValueDictionary()
_active_sessions_lock = threading.Lock()


def _record_metric(name: str, *args: Any, **kwargs: Any) -> None:
    try:
        from lib import observability
        getattr(observability, name)(*args, **kwargs)
    except Exception as exc:  # pragma: no cover - metrics never own execution
        logger.debug("execution metric %s skipped: %s", name, exc)


def _receipt_from_rust(raw: dict[str, Any]) -> ExecutionTerminalReceipt:
    return ExecutionTerminalReceipt(
        execution_id=str(raw["execution_id"]),
        kind=str(raw["kind"]),
        requested_outcome=ExecutionPhase(raw["requested_outcome"]),
        outcome=ExecutionPhase(raw["outcome"]),
        cause=str(raw["cause"]),
        invariants_satisfied=bool(raw["invariants_satisfied"]),
        resource_dispositions=tuple(
            (str(name), ResourceDisposition(disp))
            for name, disp in raw["resource_dispositions"]
        ),
        duration_seconds=float(raw["duration_seconds"]),
    )


class ExecutionSession:
    """Thread-safe, monotonic owner of one execution's live resources (Rust-backed)."""

    def __init__(
        self,
        *,
        execution_id: str,
        kind: str,
        owner_user_id: int,
        request_id: str = "",
        deadline_seconds: float | None = None,
    ) -> None:
        if isinstance(owner_user_id, bool):
            raise ValueError("ExecutionSession requires a positive owner_user_id")
        now = time.monotonic()
        created = _rust_bridge.call(
            "session_new",
            {
                "execution_id": str(execution_id or ""),
                "kind": str(kind or "execution"),
                "owner_user_id": int(owner_user_id),
                "request_id": str(request_id or ""),
                "deadline_seconds": float(deadline_seconds) if deadline_seconds is not None else None,
                "now_monotonic": now,
            },
        )
        self._handle: int = int(created["handle"])
        self.execution_id = str(execution_id)
        self.kind = str(created["kind"])
        self.owner_user_id = int(owner_user_id)
        self.request_id = str(created["request_id"])
        self.created_monotonic = now
        self.deadline_monotonic: float | None = created["deadline_monotonic"]
        self._resources: dict[str, Callable[[ExecutionSettlementContext], Any] | None] = {}
        self._terminal_receipt: ExecutionTerminalReceipt | None = None
        self._lock = threading.RLock()

        with _active_sessions_lock:
            if _active_sessions.get(self.execution_id) is not None:
                _rust_bridge.queue_drop("session_drop", {"handle": self._handle})
                self._handle = 0
                raise ValueError(f"active execution id already exists: {self.execution_id}")
            _active_sessions[self.execution_id] = self
        _record_metric("record_execution_started", self.kind, ExecutionPhase.CREATED.value)

    def __del__(self) -> None:
        handle = getattr(self, "_handle", 0)
        bridge = globals().get("_rust_bridge")
        if handle and bridge is not None:
            self._handle = 0
            bridge.queue_drop("session_drop", {"handle": handle})

    def _state(self) -> dict[str, Any]:
        return _rust_bridge.call("session_state", {"handle": self._handle})

    @property
    def phase(self) -> ExecutionPhase:
        with self._lock:
            return ExecutionPhase(self._state()["phase"])

    @property
    def dispatch_started(self) -> bool:
        with self._lock:
            return bool(self._state()["dispatch_started"])

    @property
    def cancel_requested(self) -> bool:
        with self._lock:
            return bool(self._state()["cancel_requested"])

    @property
    def is_terminal(self) -> bool:
        with self._lock:
            return self._terminal_receipt is not None

    def _advance(self, target: ExecutionPhase) -> bool:
        with self._lock:
            res = _rust_bridge.call(
                "session_advance",
                {"handle": self._handle, "target": target.value, "now_monotonic": time.monotonic()},
            )
        if res["changed"]:
            _record_metric("record_execution_phase_transition", self.kind, res["from"], res["to"])
            return True
        return False

    def mark_routed(self) -> bool:
        return self._advance(ExecutionPhase.ROUTED)

    def mark_reserved(self) -> bool:
        return self._advance(ExecutionPhase.RESERVED)

    def mark_admitted(self) -> bool:
        return self._advance(ExecutionPhase.ADMITTED)

    def mark_dispatch_started(self) -> bool:
        with self._lock:
            res = _rust_bridge.call(
                "session_mark_dispatch_started",
                {"handle": self._handle, "now_monotonic": time.monotonic()},
            )
        if res["changed"]:
            _record_metric(
                "record_execution_phase_transition",
                self.kind,
                res["from"],
                ExecutionPhase.DISPATCHING.value,
            )
            return True
        return False

    def heartbeat(self) -> None:
        with self._lock:
            _rust_bridge.call("session_heartbeat", {"handle": self._handle, "now_monotonic": time.monotonic()})

    def request_cancel(self, reason: str) -> bool:
        with self._lock:
            return bool(
                _rust_bridge.call(
                    "session_request_cancel",
                    {"handle": self._handle, "reason": str(reason or "cancelled")},
                )
            )

    def hold_resource(
        self,
        name: str,
        release: Callable[[ExecutionSettlementContext], Any],
        *,
        release_order: int = 0,
        recoverable: bool = False,
    ) -> None:
        resource_name = str(name or "").strip()
        if resource_name not in _ALLOWED_RESOURCE_NAMES:
            raise ValueError(f"unsupported execution resource name: {resource_name or '<empty>'}")
        if not callable(release):
            raise TypeError("execution resource release must be callable")
        with self._lock:
            _rust_bridge.call(
                "session_hold_resource",
                {
                    "handle": self._handle,
                    "name": resource_name,
                    "release_order": int(release_order),
                    "recoverable": bool(recoverable),
                },
            )
            self._resources[resource_name] = release

    def settle(
        self,
        outcome: ExecutionPhase,
        *,
        cause: str = "",
        on_completed: Callable[[], None] | None = None,
    ) -> ExecutionTerminalReceipt:
        if outcome not in TERMINAL_EXECUTION_PHASES:
            raise ValueError("execution outcome must be terminal")
        with self._lock:
            if self._terminal_receipt is not None:
                return self._terminal_receipt
            plan = _rust_bridge.call(
                "session_begin_settle",
                {
                    "handle": self._handle,
                    "outcome": outcome.value,
                    "cause": str(cause or ""),
                    "now_monotonic": time.monotonic(),
                },
            )
            if plan["already_settled"]:
                self._terminal_receipt = _receipt_from_rust(plan["receipt"])
                return self._terminal_receipt
            context = ExecutionSettlementContext(
                execution_id=self.execution_id,
                kind=self.kind,
                owner_user_id=self.owner_user_id,
                outcome=outcome,
                cause=str(plan["cause"]),
                dispatch_started=bool(plan["dispatch_started"]),
            )
            _record_metric(
                "record_execution_phase_transition",
                self.kind,
                plan["previous_phase"],
                ExecutionPhase.SETTLING.value,
            )
            interruption: BaseException | None = None
            dispositions: list[list[str]] = []
            for item in plan["resources"]:
                res_name = str(item["name"])
                recoverable = bool(item["recoverable"])
                release_fn = self._resources.get(res_name)
                try:
                    if release_fn is None:
                        raise RuntimeError("execution resource release is unavailable")
                    raw_disposition = release_fn(context)
                    disp = (
                        ResourceDisposition.DEFERRED
                        if raw_disposition in (ResourceDisposition.DEFERRED, "deferred")
                        else ResourceDisposition.RELEASED
                    )
                except BaseException as exc:
                    if not isinstance(exc, Exception) and interruption is None:
                        interruption = exc
                    disp = ResourceDisposition.DEFERRED if recoverable else ResourceDisposition.FAILED
                    logger.error(
                        "[ExecutionSession] resource cleanup failed "
                        "execution=%s kind=%s resource=%s recoverable=%s type=%s",
                        self.execution_id,
                        self.kind,
                        res_name,
                        recoverable,
                        type(exc).__name__,
                    )
                finally:
                    release_fn = None
                    self._resources[res_name] = None
                dispositions.append([res_name, disp.value])
                _record_metric("record_execution_resource_release", self.kind, res_name, disp.value)

            invariants_ok = interruption is None and all(d != "failed" for _, d in dispositions)
            completion_error: BaseException | None = None
            try:
                if invariants_ok and outcome is ExecutionPhase.COMPLETED and on_completed is not None:
                    on_completed()
            except BaseException as exc:
                logger.debug(
                    "[ExecutionSession] completion failed execution=%s kind=%s type=%s",
                    self.execution_id,
                    self.kind,
                    type(exc).__name__,
                )
                completion_error = exc
            finally:
                on_completed = None

            raw_receipt = _rust_bridge.call(
                "session_finalize_settle",
                {
                    "handle": self._handle,
                    "requested_outcome": outcome.value,
                    "cause": context.cause,
                    "dispositions": dispositions,
                    "interrupted": interruption is not None,
                    "completion_failed": completion_error is not None,
                    "now_monotonic": time.monotonic(),
                },
            )
            self._terminal_receipt = _receipt_from_rust(raw_receipt)
            self._resources.clear()

        with _active_sessions_lock:
            if _active_sessions.get(self.execution_id) is self:
                _active_sessions.pop(self.execution_id, None)
        _record_metric(
            "record_execution_terminal",
            self.kind,
            self._terminal_receipt.outcome.value,
            self._terminal_receipt.invariants_satisfied,
            self._terminal_receipt.duration_seconds,
        )
        if interruption is not None:
            raise interruption
        if completion_error is not None:
            raise completion_error
        return self._terminal_receipt

    def snapshot(self) -> dict[str, Any]:
        with self._lock:
            snap = _rust_bridge.call(
                "session_snapshot",
                {"handle": self._handle, "now_monotonic": time.monotonic()},
            )
            snap["held_resources"] = tuple(snap["held_resources"])
            return snap


def execution_session_for_task(task: dict) -> ExecutionSession:
    session = task.get("_executionSession")
    if not isinstance(session, ExecutionSession):
        raise ValueError("task is missing its ExecutionSession")
    return session


def _bind_acquired_resource(
    session: ExecutionSession,
    *,
    name: str,
    release: Callable[[ExecutionSettlementContext], Any],
    rollback: Callable[[], Any],
    release_order: int,
    recoverable: bool = False,
    mark_phase: Callable[[], Any] | None = None,
) -> None:
    held = False
    try:
        session.hold_resource(name, release, release_order=release_order, recoverable=recoverable)
        held = True
        if mark_phase is not None:
            mark_phase()
    except BaseException:
        if held:
            session.settle(ExecutionPhase.FAILED, cause=f"{name}_bind_failed")
        else:
            try:
                rollback()
            except Exception as exc:
                logger.error(
                    "[ExecutionSession] unbound resource rollback failed "
                    "execution=%s kind=%s resource=%s type=%s",
                    session.execution_id,
                    session.kind,
                    name,
                    type(exc).__name__,
                )
            finally:
                session.settle(ExecutionPhase.FAILED, cause=f"{name}_bind_failed")
        raise


def bind_model_route(session: ExecutionSession, release: Callable[[], Any]) -> None:
    _bind_acquired_resource(
        session,
        name="model_route",
        release=lambda _ctx: release(),
        rollback=release,
        release_order=200,
        mark_phase=session.mark_routed,
    )


def bind_billing_reservation(
    session: ExecutionSession,
    *,
    reservation_micro: int,
    settle: Callable[[], Any],
    release: Callable[[], Any],
) -> None:
    def _release(context: ExecutionSettlementContext) -> None:
        if (settle() if context.dispatch_started else release()) is False:
            raise RuntimeError("billing operation did not acknowledge settlement")

    _bind_acquired_resource(
        session,
        name="billing",
        release=_release,
        rollback=release,
        release_order=300,
        recoverable=True,
        mark_phase=(session.mark_reserved if int(reservation_micro or 0) > 0 else None),
    )


def bind_admission_lease(session: ExecutionSession, release: Callable[[], Any]) -> None:
    def _release(_context: ExecutionSettlementContext) -> None:
        if release() is False:
            raise RuntimeError("admission lease release was not acknowledged")

    _bind_acquired_resource(
        session,
        name="admission",
        release=_release,
        rollback=release,
        release_order=100,
        recoverable=True,
        mark_phase=session.mark_admitted,
    )


def bind_tool_environment(session: ExecutionSession, release: Callable[[], Any]) -> None:
    _bind_acquired_resource(
        session,
        name="tool_environment",
        release=lambda _ctx: release(),
        rollback=release,
        release_order=250,
    )


def bind_repository_scanner(session: ExecutionSession, release: Callable[[], Any]) -> None:
    _bind_acquired_resource(
        session,
        name="repository_scanner",
        release=lambda _ctx: release(),
        rollback=release,
        release_order=250,
    )


def acquire_and_bind_admission(session: ExecutionSession, controller: Any) -> str:
    try:
        lease_id = controller.acquire()
    except BaseException:
        session.settle(ExecutionPhase.FAILED, cause="admission_acquire_failed")
        raise
    bind_admission_lease(session, lambda: controller.release(lease_id))
    return str(lease_id)


def execution_outcome_for_task(task: dict, event: dict | None = None) -> ExecutionPhase:
    out = _rust_bridge.call(
        "session_outcome_for_task",
        {
            "status": str(task.get("status") or ""),
            "finish_reason": str(task.get("finishReason") or ""),
            "has_event_error": bool((event or {}).get("error")),
        },
    )
    return ExecutionPhase(out)


def settle_task_execution(task: dict, *, event: dict | None = None, cause: str = "") -> ExecutionTerminalReceipt:
    session = execution_session_for_task(task)
    return session.settle(
        execution_outcome_for_task(task, event),
        cause=cause or str(task.get("_abort_reason") or ""),
    )


def active_execution_snapshots(*, limit: int = 256) -> list[dict[str, Any]]:
    bounded_limit = max(1, min(1024, int(limit)))
    with _active_sessions_lock:
        sessions = list(_active_sessions.values())[:bounded_limit]
    return [session.snapshot() for session in sessions]


def reconcile_overdue_execution_sessions() -> int:
    now = time.monotonic()
    with _active_sessions_lock:
        sessions = list(_active_sessions.values())
    overdue = 0
    for session in sessions:
        deadline = session.deadline_monotonic
        if deadline is None or deadline > now or session.is_terminal:
            continue
        if session.request_cancel("execution_deadline_exceeded"):
            overdue += 1
            _record_metric("record_execution_deadline", session.kind)
    return overdue


__all__ = [
    "ExecutionPhase",
    "ExecutionSession",
    "ExecutionSettlementContext",
    "ExecutionTerminalReceipt",
    "ResourceDisposition",
    "TERMINAL_EXECUTION_PHASES",
    "active_execution_snapshots",
    "acquire_and_bind_admission",
    "bind_admission_lease",
    "bind_billing_reservation",
    "bind_model_route",
    "bind_tool_environment",
    "bind_repository_scanner",
    "execution_outcome_for_task",
    "execution_session_for_task",
    "reconcile_overdue_execution_sessions",
    "settle_task_execution",
]
