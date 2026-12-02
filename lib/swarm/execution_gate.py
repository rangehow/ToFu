"""Owner-addressed accounting for demand-driven SubAgent execution (Rust-backed)."""
from __future__ import annotations

from collections.abc import Callable, Hashable
import threading

from lib.llm.llm_errors import AbortedError
from lib.swarm._rust_bridge import (
    daemon_epoch as _daemon_epoch,
    defer_drop as _defer_drop,
    op as _rust_op,
)

_exec = _rust_op("execution")


class SwarmExecutionAccounting:
    def __init__(self, *, capacity: int = 0, waiter_capacity: int = 0) -> None:
        self.capacity = 0
        self.waiter_capacity = 0
        self._lock = threading.RLock()
        self._handle: int | None = None
        self._epoch: int = 0
        self._owner_ids: dict[Hashable, str] = {}
        self._next_owner_id = 0

    def _ensure_handle_locked(self) -> int:
        ep = _daemon_epoch()
        if self._handle is None or self._epoch != ep:
            self._handle = int(_exec("gate_create")["handle"])
            self._epoch = ep
            self._owner_ids.clear()
        return self._handle

    def __del__(self, _defer=_defer_drop) -> None:
        handle = getattr(self, "_handle", None)
        if handle is not None and _defer is not None:
            _defer("execution", {"action": "gate_drop", "handle": handle}, self._epoch)

    @staticmethod
    def _validate_owner(owner_key: Hashable) -> None:
        if owner_key is None or isinstance(owner_key, bool):
            raise ValueError('swarm execution owner must be explicit')
        try:
            hash(owner_key)
        except TypeError as exc:
            raise ValueError('swarm execution owner must be hashable') from exc

    def _owner_token_locked(self, owner_key: Hashable, *, create: bool) -> str:
        tok = self._owner_ids.get(owner_key)
        if tok is None and create:
            self._next_owner_id += 1
            tok = f"o{self._next_owner_id}"
            self._owner_ids[owner_key] = tok
        return tok or f"missing:{id(owner_key)}"

    def acquire(self, owner_key: Hashable, *,
                abort_check: Callable[[], bool] | None = None) -> None:
        self._validate_owner(owner_key)
        if abort_check is not None and abort_check():
            with self._lock:
                _exec("gate_record_cancelled", handle=self._ensure_handle_locked())
            raise AbortedError('swarm execution cancelled before entry')
        with self._lock:
            h = self._ensure_handle_locked()
            tok = self._owner_token_locked(owner_key, create=True)
            _exec("gate_acquire", handle=h, owner_key=tok)

    def release(self, owner_key: Hashable) -> None:
        self._validate_owner(owner_key)
        with self._lock:
            h = self._ensure_handle_locked()
            tok = self._owner_token_locked(owner_key, create=False)
            res = _exec("gate_release", handle=h, owner_key=tok)
            if not res.get("ok"):
                raise RuntimeError(res.get("message") or 'swarm execution released by non-owner')

    def resize(self, capacity: int) -> None:
        """Old feedback must not restore an execution admission ceiling."""
        if isinstance(capacity, bool) or not isinstance(capacity, int) or capacity < 1:
            raise ValueError('swarm capacity must be a positive integer')

    def snapshot(self) -> dict[str, int]:
        with self._lock:
            return _exec("gate_snapshot", handle=self._ensure_handle_locked())


_PROCESS_SWARM_EXECUTION_GATE = SwarmExecutionAccounting()


def process_swarm_execution_gate() -> SwarmExecutionAccounting:
    from lib.resource_control.adapters import bind_swarm
    bind_swarm(_PROCESS_SWARM_EXECUTION_GATE)
    return _PROCESS_SWARM_EXECUTION_GATE


__all__ = ['SwarmExecutionAccounting', 'process_swarm_execution_gate']
