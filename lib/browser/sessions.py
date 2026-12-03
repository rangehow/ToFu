"""Browser tab leases bound to one authenticated owner and one device (Rust-validated)."""

from __future__ import annotations

from dataclasses import dataclass, field
from enum import Enum
import threading
import time
import uuid

from lib.log import get_logger

from . import _rust_bridge

logger = get_logger(__name__)


class BrowserSessionMode(str, Enum):
    EPHEMERAL = 'ephemeral'
    PERSISTENT = 'persistent'


@dataclass
class BrowserSessionLease:
    lease_id: str
    owner_user_id: str
    client_id: str
    profile: str = ''
    task_id: str = ''
    mode: BrowserSessionMode = BrowserSessionMode.EPHEMERAL
    tab_id: int | None = None
    created_at: float = field(default_factory=time.time)
    expires_at: float = 0.0
    network_captures: set[str] = field(default_factory=set)
    released_at: float = 0.0

    @property
    def active(self) -> bool:
        return not self.released_at

    def public_dict(self) -> dict:
        return {
            'lease_id': self.lease_id, 'owner_user_id': self.owner_user_id,
            'client_id': self.client_id, 'profile': self.profile, 'task_id': self.task_id,
            'session': self.mode.value, 'tab_id': self.tab_id, 'created_at': self.created_at,
            'expires_at': self.expires_at or None, 'active': self.active,
        }


_leases: dict[str, BrowserSessionLease] = {}
_leases_lock = threading.RLock()
_leases_changed = threading.Condition(_leases_lock)
_lease_sweeper_thread: threading.Thread | None = None


def _lease_sweeper_loop() -> None:
    while True:
        with _leases_changed:
            deadlines = [l.expires_at for l in _leases.values() if l.active and l.expires_at]
            if not deadlines:
                _leases_changed.wait()
                continue
            _leases_changed.wait(timeout=max(0.05, min(deadlines) - time.time()))
        try:
            cleanup_expired_leases()
        except Exception as exc:
            logger.error('[Browser] lease sweep failed: %s', exc, exc_info=True)
            with _leases_changed:
                _leases_changed.wait(timeout=1.0)


def _ensure_lease_sweeper_locked() -> None:
    global _lease_sweeper_thread
    if _lease_sweeper_thread is not None and _lease_sweeper_thread.is_alive():
        _leases_changed.notify_all()
        return
    thread = threading.Thread(target=_lease_sweeper_loop, name='browser-lease-sweeper', daemon=True)
    _lease_sweeper_thread = thread
    try:
        thread.start()
    except Exception:
        _lease_sweeper_thread = None
        raise


def _normalize_owner(owner_user_id) -> str:
    return str(_rust_bridge.call('queue_validate_positive_owner',
                                 {'owner_user_id': '' if owner_user_id is None else str(owner_user_id)}))


def _choose_client(owner_user_id: str, client_id: str | None) -> tuple[str, str]:
    from .queue import get_connected_clients
    chosen = _rust_bridge.call('sessions_choose_client', {
        'clients': list(get_connected_clients(owner_user_id=owner_user_id)),
        'client_id': client_id,
    }, sanitize=True)
    return str(chosen['client_id']), str(chosen['profile'])


def acquire_browser_lease(*, owner_user_id: str, client_id: str | None = None, profile: str = '',
                          task_id: str = '', session: str | BrowserSessionMode = 'ephemeral',
                          tab_id: int | None = None, timeout: float = 120) -> BrowserSessionLease:
    cleanup_expired_leases()
    owner = _normalize_owner(owner_user_id)
    mode = session if isinstance(session, BrowserSessionMode) else BrowserSessionMode(str(session))
    cid, detected_profile = _choose_client(owner, client_id)
    now = time.time()
    lease = BrowserSessionLease(
        lease_id=str(uuid.uuid4()), owner_user_id=owner, client_id=cid,
        profile=str(profile or detected_profile), task_id=str(task_id or ''), mode=mode,
        tab_id=int(tab_id) if tab_id is not None else None, created_at=now,
        expires_at=(now + max(1.0, float(timeout))) if timeout else 0,
    )
    with _leases_changed:
        _leases[lease.lease_id] = lease
        if lease.expires_at:
            try:
                _ensure_lease_sweeper_locked()
            except Exception:
                _leases.pop(lease.lease_id, None)
                raise
    return lease


def get_browser_lease(lease_id: str) -> BrowserSessionLease | None:
    with _leases_lock:
        return _leases.get(str(lease_id or ''))


def bind_lease_tab(lease: BrowserSessionLease, tab_id: int | None) -> None:
    with _leases_lock:
        if not lease.active:
            raise RuntimeError('Browser lease has already been released')
        lease.tab_id = int(tab_id) if tab_id is not None else None


def release_browser_lease(lease: BrowserSessionLease, *, reason: str = 'complete', sender=None) -> None:
    if not lease:
        return
    from .queue import send_browser_command
    send = sender or send_browser_command
    with _leases_changed:
        if not lease.active:
            return
        captures, tab_id = list(lease.network_captures), lease.tab_id
        should_close = lease.mode is BrowserSessionMode.EPHEMERAL and tab_id is not None
        lease.network_captures.clear()
        lease.released_at = time.time()
        _leases.pop(lease.lease_id, None)
        _leases_changed.notify_all()
    for capture_id in captures:
        try:
            send('network_capture_stop', {'captureId': capture_id}, timeout=5,
                 client_id=lease.client_id, owner_user_id=lease.owner_user_id)
        except Exception as exc:
            logger.warning('[Browser] capture cleanup failed for lease %s (%s): %s', lease.lease_id[:12], capture_id, exc)
    if should_close:
        try:
            send('close_tab', {'tabId': int(tab_id)}, timeout=5,
                 client_id=lease.client_id, owner_user_id=lease.owner_user_id)
        except Exception as exc:
            logger.warning('[Browser] tab cleanup failed for lease %s (tab %s): %s', lease.lease_id[:12], tab_id, exc)


def cleanup_expired_leases(*, sender=None) -> int:
    now = time.time()
    with _leases_lock:
        expired = [l for l in _leases.values() if l.active and l.expires_at and l.expires_at <= now]
    for lease in expired:
        release_browser_lease(lease, reason='timeout', sender=sender)
    return len(expired)


def lease_status(*, owner_user_id: str, client_id: str | None = None) -> list[dict]:
    owner = _normalize_owner(owner_user_id)
    cleanup_expired_leases()
    with _leases_lock:
        leases = list(_leases.values())
    return [l.public_dict() for l in leases if l.active and l.owner_user_id == owner and (client_id is None or l.client_id == client_id)]


def lease_runtime_snapshot() -> dict:
    with _leases_lock:
        return {
            'active': len(_leases), 'capacity': 0,
            'expiring': sum(1 for l in _leases.values() if l.expires_at),
            'sweeperAlive': bool(_lease_sweeper_thread and _lease_sweeper_thread.is_alive()),
        }


__all__ = [
    'BrowserSessionMode', 'BrowserSessionLease', 'acquire_browser_lease',
    'get_browser_lease', 'bind_lease_tab', 'release_browser_lease',
    'cleanup_expired_leases', 'lease_status', 'lease_runtime_snapshot',
]
