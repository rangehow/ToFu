"""Which registered task owns the current execution context.

Entry points: :func:`task_scope` (bind one invocation's task),
:func:`current_task` (read the bound task) and
:func:`current_task_abort_check` (honor its Stop from a dispatch wait).
:func:`execute_invocation` enters the scope around the whole root/child body,
so owners below it — the provider dispatch wait sites in particular — can
publish task liveness and wait state without every call site carrying a task
argument.

Both carriers are set: a ContextVar for code that copies the execution context
(parallel tool workers, asyncio tasks) and a thread-local for the synchronous
worker path and pump threads that do not inherit it. The value is advisory
identity only; it grants no lifecycle or cancellation authority.
"""

from __future__ import annotations

from contextlib import contextmanager
from contextvars import ContextVar
import threading
from typing import Iterator

_task_var: ContextVar[dict | None] = ContextVar('tofu_current_task', default=None)
_task_thread = threading.local()


@contextmanager
def task_scope(task: dict) -> Iterator[dict]:
    """Bind ``task`` as the current execution's owning task for this scope."""
    token = _task_var.set(task)
    previous = getattr(_task_thread, 'task', None)
    _task_thread.task = task
    try:
        yield task
    finally:
        _task_thread.task = previous
        _task_var.reset(token)


def current_task() -> dict | None:
    """The task bound by the innermost :func:`task_scope`, or ``None``."""
    task = _task_var.get()
    if isinstance(task, dict):
        return task
    task = getattr(_task_thread, 'task', None)
    return task if isinstance(task, dict) else None


def current_task_abort_check():
    """Abort predicate for the current invocation, or ``None`` outside one.

    A dispatch call made on a task's behalf without an explicit caller check
    still honors Stop: provider waits can last hours, and a stopped task must
    not keep that thread parked until the provider window resets.
    """
    task = current_task()
    if task is None:
        return None

    def _aborted() -> bool:
        if task.get('aborted'):
            return True
        event = task.get('abort_event')
        return bool(event is not None and event.is_set())

    return _aborted


__all__ = ['current_task', 'current_task_abort_check', 'task_scope']
