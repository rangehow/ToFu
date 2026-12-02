"""Root execution accounting and event-driven task waiting (Rust-backed token ledger)."""

from __future__ import annotations

import asyncio
import threading
import time
from typing import Optional
import uuid

from lib.agent_core import _rust_bridge
from lib.log import get_logger, task_log_tag

logger = get_logger(__name__)


class AdmissionController:
    """Track exact execution ownership without a task admission ceiling via Rust."""

    def __init__(self, max_inflight: Optional[int] = None):
        self.max_inflight = 0
        self._lock = threading.Lock()
        self._handle: int = int(_rust_bridge.call('admission_new')['handle'])

    def __del__(self) -> None:
        handle = getattr(self, '_handle', 0)
        bridge = globals().get('_rust_bridge')
        if handle and bridge is not None:
            self._handle = 0
            bridge.queue_drop('admission_drop', {'handle': handle})

    def acquire(self) -> str:
        token = uuid.uuid4().hex
        with self._lock:
            return str(_rust_bridge.call('admission_acquire', {'handle': self._handle, 'token': token}))

    def release(self, lease_id: str | None = None) -> bool:
        with self._lock:
            return bool(
                _rust_bridge.call(
                    'admission_release',
                    {'handle': self._handle, 'lease_id': None if lease_id is None else str(lease_id or '')},
                )
            )

    def try_acquire(self) -> bool:
        return bool(self.acquire())

    def resource_snapshot(self) -> dict:
        with self._lock:
            return _rust_bridge.call('admission_snapshot', {'handle': self._handle})['resource_snapshot']

    def resize(self, capacity: int) -> None:
        _rust_bridge.call('admission_validate_resize', {'capacity': capacity})

    def shutdown(self, timeout: float = 1.0) -> None:
        """Live tokens remain owned until their execution settles."""

    @property
    def in_flight(self) -> int:
        with self._lock:
            return int(_rust_bridge.call('admission_snapshot', {'handle': self._handle})['in_flight'])

    @property
    def capacity(self) -> int:
        return 0

    def stats(self) -> dict:
        with self._lock:
            return _rust_bridge.call('admission_snapshot', {'handle': self._handle})['stats']


controller = AdmissionController()


class _Waiter:
    __slots__ = ('event', 'loop', 'terminal')

    def __init__(self, loop: asyncio.AbstractEventLoop):
        self.event = asyncio.Event()
        self.loop = loop
        self.terminal = False


_waiters: dict[str, _Waiter] = {}
_waiters_lock = threading.Lock()
_TERMINAL_STATES = ('done', 'error', 'aborted')
_term_callbacks: dict[str, list] = {}
_term_callbacks_lock = threading.Lock()


def register_waiter(task_id: str) -> None:
    try:
        loop = asyncio.get_running_loop()
    except RuntimeError:
        logger.debug('[Admission] register_waiter(%s) with no running loop', task_log_tag(task_id))
        return
    with _waiters_lock:
        _waiters[task_id] = _Waiter(loop)


def unregister_waiter(task_id: str) -> None:
    with _waiters_lock:
        _waiters.pop(task_id, None)


def notify_task(task_id: str, *, terminal: bool = False) -> None:
    with _waiters_lock:
        w = _waiters.get(task_id)
    if w is not None:
        if terminal:
            w.terminal = True
        try:
            if w.loop.is_running():
                w.loop.call_soon_threadsafe(w.event.set)
            else:
                w.event.set()
        except RuntimeError as e:
            logger.debug('[Admission] notify_task(%s) loop signal failed: %s', task_log_tag(task_id), e)
    if terminal:
        fire_terminal_callbacks(task_id)


async def wait_for_event(task_id: str, *, timeout: float) -> bool:
    with _waiters_lock:
        w = _waiters.get(task_id)
    if w is None:
        await asyncio.sleep(min(timeout, 0.1))
        return False
    try:
        await asyncio.wait_for(w.event.wait(), timeout=timeout)
    except asyncio.TimeoutError:
        return False
    w.event.clear()
    return True


def on_terminal(task_id: str, fn):
    with _term_callbacks_lock:
        _term_callbacks.setdefault(task_id, []).append(fn)

    def unsubscribe():
        with _term_callbacks_lock:
            callbacks = _term_callbacks.get(task_id)
            if callbacks and fn in callbacks:
                callbacks.remove(fn)
                if not callbacks:
                    _term_callbacks.pop(task_id, None)
    return unsubscribe


def fire_terminal_callbacks(task_id: str) -> None:
    with _term_callbacks_lock:
        callbacks = _term_callbacks.pop(task_id, None)
    if not callbacks:
        return
    for fn in callbacks:
        try:
            fn(task_id)
        except Exception as e:
            logger.error('[Admission] terminal callback for task=%s failed: %s', task_log_tag(task_id), e, exc_info=True)


async def await_terminal(task: dict, *, timeout_s: float) -> bool:
    if task.get('status') in _TERMINAL_STATES:
        return True
    task_id = task.get('id') or ''
    deadline = time.time() + timeout_s
    while task.get('status') not in _TERMINAL_STATES:
        remaining = deadline - time.time()
        if remaining <= 0:
            return False
        await wait_for_event(task_id, timeout=min(remaining, 1.0))
    return True


__all__ = [
    'AdmissionController', 'controller',
    'register_waiter', 'unregister_waiter', 'notify_task',
    'wait_for_event', 'await_terminal',
    'on_terminal', 'fire_terminal_callbacks',
]
