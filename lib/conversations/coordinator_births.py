"""Worker births that complete after delegate_project_work has returned."""
from __future__ import annotations

import contextvars
import threading
import time
from collections.abc import Callable, Iterable
from dataclasses import dataclass, field

from lib.conversations import _rust_bridge as _rb
from lib.log import get_logger

logger = get_logger(__name__)
BIRTHS_KEY = '_coordinatorWorkerBirths'
WAIT_SLICE_SECONDS = 0.25
_LOCK = threading.Lock()


@dataclass(eq=False)
class Birth:
    assignment_id: str
    conversation_id: str
    title: str
    digest: str
    started: float = field(default_factory=time.monotonic)
    done: threading.Event = field(default_factory=threading.Event)
    result: dict | None = None
    failure: dict | None = None
    early: bool = False
    adopted: bool = False
    withdrawn: bool = False
    finished: bool = False
    withdraw: Callable[['Birth'], None] | None = None


class BirthFailed(Exception):
    def __init__(self, payload: dict):
        super().__init__(payload.get('error') or 'Worker birth failed')
        self.payload = payload


def spawn(body: Callable[[], None], name: str) -> None:
    threading.Thread(target=contextvars.copy_context().run, args=(body,), name=name, daemon=True).start()


class BirthWithdrawn(RuntimeError):
    pass


def start(task: dict, *, assignment_id: str, conversation_id: str, title: str, digest: str,
          run: Callable[[], dict], refusal: Callable[[BaseException], dict],
          conflict: Callable[[], Exception], early: bool = False,
          withdraw: Callable[[Birth], None] | None = None) -> Birth:
    with _LOCK:
        births = task.setdefault(BIRTHS_KEY, {})
        birth = births.get(assignment_id)
        if birth is not None and birth.early and not birth.adopted and not birth.withdrawn:
            if birth.digest != digest:
                raise conflict()
            birth.adopted = not early
            return birth
        if birth is not None and not birth.done.is_set():
            if birth.digest != digest:
                raise conflict()
            return birth
        birth = Birth(assignment_id, conversation_id, title, digest, early=early, withdraw=withdraw)
        births[assignment_id] = birth

    def body():
        try:
            if birth.withdrawn:
                raise BirthWithdrawn('No dispatched call adopted this delegation; it never started')
            birth.result = run()
        except Exception as error:
            birth.failure = refusal(error)
            logger.warning('[Coordinator] Worker birth refused task=%s assignment=%s: %s', task.get('id'), assignment_id, error)
        finally:
            with _LOCK:
                birth.finished = True
                withdraw_now = birth.withdrawn and birth.failure is None
            logger.info('[Coordinator] Worker birth %s task=%s assignment=%s in %.1fs%s',
                        'refused' if birth.failure is not None else 'completed', task.get('id'), assignment_id,
                        time.monotonic() - birth.started, ' (started while its response streamed)' if birth.early else '')
            if withdraw_now:
                _withdraw(task, birth)
            birth.done.set()

    spawn(body, 'coordinator-birth-' + assignment_id[:8])
    return birth


def _withdraw(task: dict, birth: Birth) -> None:
    try:
        birth.withdraw(birth)
        logger.info('[Coordinator] withdrew unadopted early Worker task=%s assignment=%s', task.get('id'), birth.assignment_id)
    except Exception as error:
        logger.error('[Coordinator] could not withdraw unadopted early Worker task=%s assignment=%s: %s',
                     task.get('id'), birth.assignment_id, error, exc_info=True)


def withdraw_unadopted(task: dict) -> list[Birth]:
    now, marked = [], []
    with _LOCK:
        for b in (task.get(BIRTHS_KEY) or {}).values():
            if b.early and not b.adopted and not b.withdrawn:
                b.withdrawn = True
                marked.append(b)
                if b.finished and b.failure is None:
                    now.append(b)
    for b in now:
        _withdraw(task, b)
    return marked


def _selected(task: dict, ids: Iterable[str] | None) -> list[Birth]:
    with _LOCK:
        births = dict(task.get(BIRTHS_KEY) or {})
    return list(births.values()) if ids is None else [births[i] for i in ids if i in births]


def recorded(task: dict, ids: Iterable[str] | None = None) -> list[Birth]:
    return _selected(task, ids)


def unfinished(task: dict, ids: Iterable[str] | None = None) -> list[Birth]:
    return [b for b in _selected(task, ids) if not b.done.is_set()]


def failures(task: dict, ids: Iterable[str] | None = None) -> dict[str, Birth]:
    return {b.assignment_id: b for b in _selected(task, ids) if b.done.is_set() and b.failure is not None}


def wait(task: dict, ids: Iterable[str] | None, *, deadline: float | None, interrupted: Callable[[], bool]) -> list[Birth]:
    while True:
        pending = unfinished(task, ids)
        remaining = None if deadline is None else deadline - time.monotonic()
        if not pending or (remaining is not None and remaining <= 0) or interrupted():
            return pending
        pending[0].done.wait(WAIT_SLICE_SECONDS if remaining is None else min(WAIT_SLICE_SECONDS, remaining))


def row(birth: Birth) -> dict:
    return _rb.invoke('domain_batch2_ops', 'build_birth_row',
        assignment_id=birth.assignment_id, conversation_id=birth.conversation_id,
        title=birth.title, failure=birth.failure)


def rows(task: dict, *, exclude: set[str]) -> list[dict]:
    return [row(b) for b in _selected(task, None)
            if b.assignment_id not in exclude and not b.withdrawn and not (b.done.is_set() and b.failure is None)]
