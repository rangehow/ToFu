"""lib/agent_inbox — Per-key model-facing inbox for async notifications (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from ._state import _PRIORITY, _inboxes, _lock, _tombstones
from ._queue import (
    clear,
    consume,
    consume_peer,
    drain,
    enqueue,
    enqueue_after_durable_commit,
    has_pending,
    is_tombstoned,
    peek,
    pending_items,
    reset_for_test,
    stats,
    untombstone,
)
from ._format import _escape, format_swarm_update

logger = get_logger(__name__)

__all__ = [
    'enqueue', 'enqueue_after_durable_commit', 'drain', 'consume', 'consume_peer',
    'peek', 'pending_items', 'has_pending', 'is_tombstoned', 'clear',
    'untombstone', 'reset_for_test', 'stats',
    'format_swarm_update', '_escape',
    '_PRIORITY', '_inboxes', '_lock', '_tombstones',
]
