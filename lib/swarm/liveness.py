"""lib/swarm/liveness.py — the swarm's view of the ONE agent liveness judgement (Rust-backed)."""

from __future__ import annotations

import contextlib
import contextvars
import math
import threading
import time

from lib.log import get_logger
from lib.swarm._rust_bridge import (
    daemon_epoch as _daemon_epoch,
    defer_drop as _defer_drop,
    op as _rust_op,
)

logger = get_logger(__name__)
_exec = _rust_op("execution")

__all__ = ['ProgressBeacon', 'thread_progress_sink', 'notify_tool_progress']


class ProgressBeacon:
    """Thread-safe record of when each agent last showed a sign of life (Rust state)."""

    __slots__ = ('_lock', '_stall_timeout', '_created', '_tasks', '_handle', '_epoch')

    def __init__(self, stall_timeout: float | None = None):
        if stall_timeout is None:
            from lib.tasks_pkg.liveness import stall_threshold_seconds
            threshold = stall_threshold_seconds()
            stall_timeout = threshold if threshold > 0 else math.inf
        self._lock = threading.Lock()
        self._stall_timeout = float(stall_timeout)
        self._created = time.monotonic()
        self._tasks: dict[str, dict] = {}
        self._handle: int | None = None
        self._epoch: int = 0

    def _ensure_handle_locked(self) -> int:
        ep = _daemon_epoch()
        if self._handle is None or self._epoch != ep:
            wire_timeout = None if not math.isfinite(self._stall_timeout) else self._stall_timeout
            self._handle = int(_exec("beacon_create", stall_timeout=wire_timeout)["handle"])
            self._epoch = ep
        return self._handle

    def __del__(self, _defer=_defer_drop) -> None:
        handle = getattr(self, "_handle", None)
        if handle is not None and _defer is not None:
            _defer("execution", {"action": "beacon_drop", "handle": handle}, self._epoch)

    def touch(self, agent_id: str, note: str = '') -> None:
        if not agent_id:
            return
        now = time.monotonic()
        with self._lock:
            _exec("beacon_touch", handle=self._ensure_handle_locked(),
                  agent_id=agent_id, note=note or "", now=now)

    def begin_persistence_wait(self, agent_id: str, token: object) -> None:
        now = time.monotonic()
        with self._lock:
            _exec("beacon_begin_persistence_wait", handle=self._ensure_handle_locked(),
                  agent_id=agent_id, token=f"tok:{id(token)}", now=now)

    def end_persistence_wait(self, agent_id: str, token: object, *, acknowledged: bool) -> None:
        now = time.monotonic()
        with self._lock:
            _exec("beacon_end_persistence_wait", handle=self._ensure_handle_locked(),
                  agent_id=agent_id, token=f"tok:{id(token)}",
                  acknowledged=bool(acknowledged), now=now)

    def bind(self, agent_id: str, task: dict) -> None:
        if not agent_id:
            return
        now = time.monotonic()
        with self._lock:
            _exec("beacon_ensure_tracked", handle=self._ensure_handle_locked(),
                  agent_id=agent_id, now=now)
            self._tasks[agent_id] = task

    def unbind(self, agent_id: str, task: dict) -> None:
        now = time.monotonic()
        with self._lock:
            if self._tasks.get(agent_id) is not task:
                return
            del self._tasks[agent_id]
            _exec("beacon_mark_settled", handle=self._ensure_handle_locked(),
                  agent_id=agent_id, now=now)

    def forget(self, agent_id: str) -> None:
        if not agent_id:
            return
        with self._lock:
            self._tasks.pop(agent_id, None)
            if self._handle is not None and self._epoch == _daemon_epoch():
                _exec("beacon_forget", handle=self._handle, agent_id=agent_id)

    def tracked_agents(self) -> list[str]:
        with self._lock:
            if self._handle is None or self._epoch != _daemon_epoch():
                return []
            return list(_exec("beacon_tracked_agents", handle=self._handle))

    def _evaluate(self, agent_id: str | None = None) -> dict:
        from lib.fs_keepalive import filesystem_resumed_at, filesystem_unresponsive
        from lib.tasks_pkg.liveness import judge
        with self._lock:
            if self._handle is None or self._epoch != _daemon_epoch():
                return {"judged": [], "seconds_since_activity": 0.0,
                        "is_making_progress": True, "stalled_agents": [], "tracked_count": 0}
            handle = self._handle
            tasks_snapshot = dict(self._tasks)
        frozen = bool(filesystem_unresponsive())
        floor = float(filesystem_resumed_at()[0])
        now, wall = time.monotonic(), time.time()
        bound_verdicts: dict[str, list] = {}
        ids_to_judge = [agent_id] if agent_id is not None else list(tasks_snapshot)
        for aid in ids_to_judge:
            task = tasks_snapshot.get(aid)
            if task is not None and task.get('status') == 'running' and not task.get('aborted'):
                try:
                    verdict = judge(task, wall, self._stall_timeout)
                except Exception as error:
                    logger.error('[Beacon] LIVENESS PROBE BROKEN for %s (%s) — assuming '
                                 'alive; while this persists it cannot be judged stalled',
                                 aid, error, exc_info=True)
                    verdict = None
                silent = 0.0 if verdict is None else float(verdict.silent_seconds)
                stalled = verdict is not None and verdict.state == 'wedged'
                bound_verdicts[aid] = [bool(stalled), silent]
        return _exec(
            "beacon_evaluate_judgements",
            handle=handle,
            agent_id=agent_id,
            bound_verdicts=bound_verdicts,
            frozen=frozen,
            floor=floor,
            now=now,
        )

    def _judgements(self, agent_id: str | None = None) -> list[tuple[str, bool, float, str]]:
        return [tuple(row) for row in self._evaluate(agent_id)["judged"]]

    def seconds_since_activity(self, agent_id: str | None = None) -> float:
        return float(self._evaluate(agent_id)["seconds_since_activity"])

    def is_making_progress(self, agent_id: str | None = None) -> bool:
        try:
            return bool(self._evaluate(agent_id)["is_making_progress"])
        except Exception as e:
            logger.error('[Beacon] LIVENESS PROBE BROKEN (%s) — assuming alive; '
                         'while this persists NO agent can be judged stalled '
                         'and the swarm has NO stopping condition', e, exc_info=True)
            return True

    def stalled_agents(self) -> list[tuple[str, float, str]]:
        return [tuple(row) for row in self._evaluate()["stalled_agents"]]

    @property
    def stall_timeout(self) -> float:
        return self._stall_timeout

    def describe(self) -> str:
        try:
            ev = self._evaluate()
            return (f"agents={ev['tracked_count']} quiet_for={ev['seconds_since_activity']:.0f}s "
                    f"stall_at={self._stall_timeout:.0f}s")
        except Exception as e:
            logger.debug('[Beacon] describe failed: %s', e)
            return f'(beacon describe failed: {e})'


_PROGRESS_SINK: contextvars.ContextVar = contextvars.ContextVar(
    'tofu_progress_sink', default=None)


@contextlib.contextmanager
def thread_progress_sink(beacon: 'ProgressBeacon | None', agent_id: str):
    if beacon is None or not agent_id:
        yield
        return
    token = _PROGRESS_SINK.set((beacon, agent_id))
    try:
        yield
    finally:
        try:
            _PROGRESS_SINK.reset(token)
        except ValueError as e:
            logger.debug('[Beacon] sink reset skipped: %s', e)


def notify_tool_progress(note: str = 'tool_output') -> None:
    try:
        bound = _PROGRESS_SINK.get()
        if not bound:
            return
        beacon, agent_id = bound
        beacon.touch(agent_id, note)
    except Exception as e:
        logger.debug('[Beacon] tool progress notify failed: %s', e)
