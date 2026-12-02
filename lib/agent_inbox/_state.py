"""lib/agent_inbox/_state.py — Process-wide inbox state backed by pure-Rust `agent_exec`."""

from __future__ import annotations

import threading
from typing import Any

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)

_PRIORITY: dict[str, int] = {'now': 0, 'next': 1, 'later': 2}
_lock = threading.RLock()


class _RustTombstoneSet:
    def __contains__(self, key: object) -> bool:
        return isinstance(key, str) and bool(_tail_call('agent_inbox.is_tombstoned', {'task_id': key}))

    def add(self, key: str) -> None:
        with _lock:
            _tail_call('agent_inbox.tombstone_add', {'task_id': str(key)})

    def discard(self, key: str) -> None:
        with _lock:
            _tail_call('agent_inbox.tombstone_discard', {'task_id': str(key)})

    def clear(self) -> None:
        with _lock:
            _tail_call('agent_inbox.tombstone_clear', {})

    def __iter__(self):
        return iter(_tail_call('agent_inbox.tombstone_list', {}))

    def __len__(self) -> int:
        return len(_tail_call('agent_inbox.tombstone_list', {}))

    def __bool__(self) -> bool:
        return len(self) > 0


class _RustInboxMap:
    def get(self, key: str, default: Any = None) -> Any:
        items = _tail_call('agent_inbox.pending_items', {'task_id': str(key)})
        return items if items else default

    def __getitem__(self, key: str) -> list[dict[str, Any]]:
        items = _tail_call('agent_inbox.pending_items', {'task_id': str(key)})
        if not items:
            raise KeyError(key)
        return items

    def __contains__(self, key: object) -> bool:
        return isinstance(key, str) and int(_tail_call('agent_inbox.peek', {'task_id': key})) > 0

    def __iter__(self):
        return iter(_tail_call('agent_inbox.stats', {}))

    def __len__(self) -> int:
        return len(_tail_call('agent_inbox.stats', {}))

    def __bool__(self) -> bool:
        return len(self) > 0


class _RustConsumedSlot:
    __slots__ = ('_tid',)

    def __init__(self, tid: str) -> None:
        self._tid = tid

    def __len__(self) -> int:
        return int(_tail_call('agent_inbox.consumed_info', {'task_id': self._tid})['count'])

    def __contains__(self, item: object) -> bool:
        return bool(_tail_call('agent_inbox.consumed_info', {
            'task_id': self._tid, 'check_id': str(item),
        })['contains'])

    def __iter__(self):
        return iter(_tail_call('agent_inbox.consumed_info', {
            'task_id': self._tid, 'include_ids': True,
        })['ids'])

    def __bool__(self) -> bool:
        return len(self) > 0


class _RustConsumedMap:
    def __contains__(self, key: object) -> bool:
        return isinstance(key, str) and bool(
            _tail_call('agent_inbox.consumed_info', {'task_id': key})['present'])

    def __getitem__(self, key: str) -> _RustConsumedSlot:
        if key not in self:
            raise KeyError(key)
        return _RustConsumedSlot(key)

    def get(self, key: str, default: Any = None) -> Any:
        return _RustConsumedSlot(key) if key in self else default

    def __len__(self) -> int:
        return int(_tail_call('agent_inbox.consumed_info', {})['count'])

    def __bool__(self) -> bool:
        return len(self) > 0

    def __iter__(self):
        return iter(_tail_call('agent_inbox.consumed_info', {})['keys'])


_inboxes: Any = _RustInboxMap()
_tombstones: Any = _RustTombstoneSet()
_consumed_queue_ids: Any = _RustConsumedMap()
