"""Bounded native-adapter read admission; no content, cookies, threads or I/O (Rust-backed)."""
from __future__ import annotations

import threading
import time

from . import _rust_bridge

_LOCK = threading.Lock()
_ROUTES: dict[tuple[str, str, str], dict] = {}
_ROUTES_ID = id(_ROUTES)
_TTL = 900


class SiteReadThrottled(RuntimeError):
    pass


def _sync_reset_locked() -> None:
    global _ROUTES_ID
    cur_id = id(_ROUTES)
    if cur_id != _ROUTES_ID or not _ROUTES:
        _rust_bridge.call('site_pacing_clear')
        _ROUTES_ID = cur_id


def admit(owner, device, site, *, interval_s, cooldown_s):
    key = (str(owner), str(device), str(site))
    now = time.monotonic()
    with _LOCK:
        _sync_reset_locked()
        bounded_cd = float(_rust_bridge.call('site_pacing_admit', {
            'owner': key[0],
            'device': key[1],
            'site': key[2],
            'interval_s': float(interval_s),
            'cooldown_s': float(cooldown_s),
            'now': float(now),
        }))
        for route, state in list(_ROUTES.items()):
            if now - state['seen'] > _TTL:
                del _ROUTES[route]
        _ROUTES[key] = {'seen': now}
    return key, int(bounded_cd) if bounded_cd.is_integer() else bounded_cd


def settle(ticket, *, empty=False, blocked=False):
    key, cooldown_s = ticket
    now = time.monotonic()
    with _LOCK:
        if key not in _ROUTES:
            return
        _rust_bridge.call('site_pacing_settle', {
            'owner': key[0],
            'device': key[1],
            'site': key[2],
            'cooldown_s': float(cooldown_s),
            'empty': bool(empty),
            'blocked': bool(blocked),
            'now': float(now),
        })
        _ROUTES[key]['seen'] = now
