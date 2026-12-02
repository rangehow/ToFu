"""lib/scheduler/timer/_lease.py — per-timer watcher lease (crash-reclaim)."""

from __future__ import annotations

import os
import uuid

from lib.log import get_logger

logger = get_logger(__name__)
WATCHER_LEASE_KIND = 'timer-watcher'
WATCHER_LEASE_TTL = 120.0


def _store():
    from lib.runtime.runtime_state_store import get_store
    return get_store()


def claim_watcher_lease(timer_id: str, *, ttl: float = WATCHER_LEASE_TTL) -> str | None:
    token = f'{os.getpid()}:{uuid.uuid4().hex}'
    try:
        if _store().set_value_nx(WATCHER_LEASE_KIND, str(timer_id), token, ttl):
            return token
    except Exception as exc:
        logger.warning('[Timer:%s] watcher lease claim failed: %s', timer_id, exc)
    return None


def renew_watcher_lease(timer_id: str, token: str, *, ttl: float = WATCHER_LEASE_TTL) -> bool:
    try:
        store = _store()
        if store.get_value(WATCHER_LEASE_KIND, str(timer_id)) != token:
            return False
        store.set_value(WATCHER_LEASE_KIND, str(timer_id), token, ttl)
        return True
    except Exception as exc:
        logger.warning('[Timer:%s] watcher lease renew error: %s', timer_id, exc)
        return True


def release_watcher_lease(timer_id: str, token: str) -> None:
    try:
        store = _store()
        if store.get_value(WATCHER_LEASE_KIND, str(timer_id)) != token:
            return
        store.set_value(WATCHER_LEASE_KIND, str(timer_id), '', 0.2)
        store.release_lease(WATCHER_LEASE_KIND, str(timer_id))
    except Exception as exc:
        logger.debug('[Timer:%s] watcher lease release failed: %s', timer_id, exc)
