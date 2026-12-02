"""Required terminal handoff, independent of task persistence and observers (Rust-backed)."""

from __future__ import annotations

from collections.abc import Callable
from copy import deepcopy
from dataclasses import dataclass, field
import threading

from lib.agent_core import _rust_bridge

TERMINAL_STATUSES = frozenset({'done', 'error', 'aborted', 'interrupted'})


@dataclass
class TerminalDelivery:
    task_id: str
    owner_user_id: int
    receiver: Callable[[dict], object]
    persistence_preparer: Callable[[dict, str, int], dict] | None = None
    _prepared: dict | None = field(default=None, init=False)
    _preparation_identity: list | None = field(default=None, init=False)
    _preparing: bool = field(default=False, init=False)
    _acknowledged: bool = field(default=False, init=False)
    _lock: threading.RLock = field(default_factory=threading.RLock, init=False)
    _delivering: bool = field(default=False, init=False)

    def _check_identity(self, task: dict) -> None:
        uid = task.get('_userId')
        _rust_bridge.call(
            'terminal_validate_identity',
            {
                'expected_task_id': self.task_id,
                'expected_owner_user_id': self.owner_user_id,
                'actual_task_id': task.get('id') if isinstance(task.get('id'), str) else None,
                'actual_owner_user_id': uid if type(uid) is int else None,
            },
        )

    def prepare_persistence(self, task: dict, content: str, content_epoch: int) -> dict | None:
        self._check_identity(task)
        if task.get('status') not in TERMINAL_STATUSES or self.persistence_preparer is None:
            return None
        identity = _rust_bridge.call(
            'terminal_persistence_identity',
            {'status': task['status'], 'content_epoch': content_epoch, 'content': content},
        )
        with self._lock:
            if self._prepared is not None:
                if identity != self._preparation_identity:
                    raise ValueError('terminal persistence input changed')
                return deepcopy(self._prepared)
            if self._preparing:
                raise RuntimeError('recursive terminal persistence preparation')
            self._preparing = True
            try:
                value = self.persistence_preparer(task, content, content_epoch)
                self._prepared = _rust_bridge.call(
                    'terminal_canonicalize_payload',
                    {'value': value},
                    strict=True,
                )
                self._preparation_identity = identity
                return deepcopy(self._prepared)
            finally:
                self._preparing = False

    def deliver(self, task: dict) -> None:
        self._check_identity(task)
        if task.get('status') not in TERMINAL_STATUSES:
            return
        with self._lock:
            if self._acknowledged:
                return
            if self._delivering:
                raise RuntimeError('recursive terminal delivery')
            self._delivering = True
            try:
                if self.receiver(task) is False:
                    raise RuntimeError('terminal receiver did not acknowledge')
                self._acknowledged = True
            finally:
                self._delivering = False


def bind_terminal_delivery(
    task: dict,
    receiver: Callable[[dict], object],
    *,
    persistence_preparer: Callable[[dict, str, int], dict] | None = None,
) -> None:
    if not task.get('id') or type(task.get('_userId')) is not int or task['_userId'] < 1:
        raise ValueError('terminal delivery requires owned task identity')
    if not callable(receiver) or '_terminalDelivery' in task:
        raise ValueError('terminal delivery requires one callable receiver')
    if persistence_preparer is not None and not callable(persistence_preparer):
        raise ValueError('terminal persistence preparer must be callable')
    task['_terminalDelivery'] = TerminalDelivery(task['id'], task['_userId'], receiver, persistence_preparer)


def deliver_terminal(task: dict) -> None:
    delivery = task.get('_terminalDelivery')
    if delivery is not None:
        if not isinstance(delivery, TerminalDelivery):
            raise ValueError('invalid terminal delivery port')
        delivery.deliver(task)


def prepare_terminal_persistence(task: dict, *, content: str, content_epoch: int) -> dict | None:
    delivery = task.get('_terminalDelivery')
    if delivery is None:
        return None
    if not isinstance(delivery, TerminalDelivery):
        raise ValueError('invalid terminal delivery port')
    return delivery.prepare_persistence(task, content, content_epoch)
