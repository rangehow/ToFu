"""lib/agent_inbox/_queue.py — Thread-safe queue operations backed by pure-Rust `agent_exec`."""

from __future__ import annotations

import threading  # noqa: F401
import time
from typing import Any, Callable

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call
from ._state import _PRIORITY, _lock  # noqa: F401

logger = get_logger(__name__)


def enqueue(
    task_id: str,
    value: str,
    *,
    mode: str,
    priority: str = 'later',
    agent_id: str = '',
    extra: dict | None = None,
    durable: bool = False,
) -> bool:
    """Enqueue a notification for *task_id*."""
    if not task_id:
        logger.warning('[Inbox] enqueue with empty task_id, dropping')
        return False
    with _lock:
        res = _tail_call('agent_inbox.enqueue', {
            'task_id': task_id, 'value': value, 'mode': mode,
            'priority': priority, 'agent_id': agent_id,
            'extra': extra, 'durable': bool(durable), 'timestamp': time.time(),
        }, sanitize=True, strict=False)
    if res.get('invalid_priority'):
        logger.warning('[Inbox:%s] unknown priority %r, falling back to later', task_id, priority)
    if res.get('durable_fenced_queue_id') is not None:
        logger.warning('[Inbox:%s] durable item %s is fenced as consumed but its queue row still stands; delivering it',
                       task_id, res['durable_fenced_queue_id'])
    if not res['accepted']:
        if res.get('reason') == 'tombstoned':
            logger.debug('[Inbox:%s] enqueue (mode=%s agent=%s) dropped — task ended',
                         task_id, mode, agent_id or '?')
        return False
    logger.debug('[Inbox:%s] enqueued mode=%s priority=%s agent=%s len=%d (depth=%d)',
                 task_id, mode, res['priority'], agent_id or '?', len(value), int(res['depth']))
    return True


def enqueue_after_durable_commit(
    task_id: str,
    value: str,
    commit: Callable[[], Any],
    *,
    mode: str,
    priority: str = 'later',
    agent_id: str = '',
    extra: dict | None = None,
) -> tuple[bool, Any]:
    """Commit durable authority, then expose its wakeup item to the worker."""
    if not task_id:
        return False, None
    qid = (extra or {}).get('queueId')
    with _lock:
        if not _tail_call('agent_inbox.can_enqueue', {
            'task_id': task_id, 'queue_id': qid,
        }, sanitize=True, strict=False):
            return False, None
        committed = commit()
        _tail_call('agent_inbox.enqueue_committed', {
            'task_id': task_id, 'value': value, 'mode': mode,
            'priority': priority, 'agent_id': agent_id,
            'extra': extra, 'timestamp': time.time(),
        }, sanitize=True, strict=False)
    return True, committed


def drain(
    task_id: str,
    *,
    max_items: int = 0,
    modes: list[str] | None = None,
    exclude_modes: list[str] | None = None,
) -> list[dict[str, Any]]:
    """Remove and return queued items for *task_id*, sorted by priority."""
    if not task_id:
        return []
    with _lock:
        result = _tail_call('agent_inbox.drain', {
            'task_id': task_id,
            'max_items': int(max_items),
            'modes': list(modes) if modes is not None else None,
            'exclude_modes': list(exclude_modes) if exclude_modes is not None else None,
        })
    if result:
        logger.info('[Inbox:%s] drained %d item(s): %s',
                    task_id, len(result), [(it.get('mode'), it.get('agent_id', '?')) for it in result])
    return result


def consume(task_id: str, agent_ids) -> int:
    """Drop queued items whose ``agent_id`` is in *agent_ids*."""
    if not task_id or not agent_ids:
        return 0
    ids = [str(a) for a in agent_ids]
    with _lock:
        removed = int(_tail_call('agent_inbox.consume', {'task_id': task_id, 'agent_ids': ids}))
    if removed:
        logger.info('[Inbox:%s] consumed %d already-delivered item(s) for agents=%s',
                    task_id, removed, sorted(set(ids)))
    return removed


def consume_peer(task_id: str, queue_ids) -> int:
    """Drop queued peer-message items whose ``queueId`` is in *queue_ids* and fence them."""
    if not task_id or not queue_ids:
        return 0
    ids = [str(q) for q in queue_ids if q]
    if not ids:
        return 0
    with _lock:
        removed = int(_tail_call('agent_inbox.consume_peer', {'task_id': task_id, 'queue_ids': ids}))
    if removed:
        logger.info('[Inbox:%s] consumed %d peer item(s) already dispatched via the durable queue lane (queueIds=%s)',
                    task_id, removed, sorted(set(ids)))
    return removed


def peek(task_id: str) -> int:
    """Return the number of pending items for *task_id* without consuming them."""
    if not task_id:
        return 0
    with _lock:
        return int(_tail_call('agent_inbox.peek', {'task_id': task_id}))


def has_pending(task_id: str, *, modes: list[str] | None = None) -> bool:
    """Return whether the inbox has an item matching ``modes``."""
    if not task_id:
        return False
    with _lock:
        return bool(_tail_call('agent_inbox.has_pending', {
            'task_id': task_id,
            'modes': list(modes) if modes is not None else None,
        }))


def pending_items(task_id: str, *, modes: list[str] | None = None) -> list[dict[str, Any]]:
    """Read-only snapshot of pending items for policy gates."""
    if not task_id:
        return []
    with _lock:
        return list(_tail_call('agent_inbox.pending_items', {
            'task_id': task_id,
            'modes': list(modes) if modes is not None else None,
        }))


def is_tombstoned(task_id: str) -> bool:
    """Return True if *task_id*'s inbox slot has been tombstoned."""
    if not task_id:
        return False
    with _lock:
        return bool(_tail_call('agent_inbox.is_tombstoned', {'task_id': task_id}))


def clear(task_id: str, *, modes: list[str] | None = None) -> int:
    """Discard queued items for *task_id* AND tombstone the slot."""
    if not task_id:
        return 0
    with _lock:
        n = int(_tail_call('agent_inbox.clear', {
            'task_id': task_id,
            'modes': list(modes) if modes is not None else None,
        }))
    if n:
        logger.info('[Inbox:%s] cleared %d unread item(s) (modes=%s)',
                    task_id, n, modes if modes is not None else 'ALL')
    return n


def untombstone(key: str) -> None:
    """Remove *key* from the tombstone set so its inbox can be re-created."""
    if not key:
        return
    with _lock:
        _tail_call('agent_inbox.untombstone', {'key': key})


def reset_for_test(task_id: str = '') -> None:
    """Wipe all state (or just one task_id's state). Test-only helper."""
    with _lock:
        _tail_call('agent_inbox.reset_for_test', {'task_id': task_id or ''})


def stats() -> dict[str, int]:
    """Return ``{task_id: queue_depth}`` snapshot for diagnostics."""
    with _lock:
        return dict(_tail_call('agent_inbox.stats', {}))
