"""Which registered task owns the current execution context.

Entry points: :func:`task_scope` (bind one invocation's task),
:func:`current_task` (read the bound task) and
:func:`current_task_abort_check` (honor its Stop from a dispatch wait).
:func:`execute_invocation` enters the scope around the whole root/child body,
so owners below it — the provider dispatch wait sites in particular — can
publish task liveness and wait state without every call site carrying a task
argument.

One ContextVar carries the invocation for synchronous execution and code that
copies the execution context (parallel tool workers, asyncio tasks). A
thread-local fallback would leak the identity between asyncio tasks sharing
one thread. A thread without a bound/copied context is not part of the
invocation. The value does not itself grant lifecycle or route authority.
"""

from __future__ import annotations

from contextlib import contextmanager
from contextvars import ContextVar
from typing import Iterator

_task_var: ContextVar[dict | None] = ContextVar('tofu_current_task', default=None)


@contextmanager
def task_scope(task: dict) -> Iterator[dict]:
    """Bind ``task`` as the current execution's owning task for this scope."""
    token = _task_var.set(task)
    try:
        yield task
    finally:
        _task_var.reset(token)


def current_task() -> dict | None:
    """The task bound by the innermost :func:`task_scope`, or ``None``."""
    return _task_var.get()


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
