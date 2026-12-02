"""Exact browser HTTP request ownership; authentication remains middleware-owned (Rust-backed)."""
from __future__ import annotations

import threading
import time
from dataclasses import dataclass
from typing import Callable

from . import _rust_bridge


@dataclass(frozen=True, slots=True)
class BrowserPollAdmissionDecision:
    allowed: bool
    code: str = ''
    retry_after_seconds: int = 0
    client_protocol_version: int = 0


@dataclass(slots=True)
class BrowserPollLease:
    credential_fingerprint: str
    owner_user_id: str = ''
    released: bool = False
    identity: str = ''


class BrowserPollAdmission:
    """Account for live requests without admission/rate/TTL quotas."""

    def __init__(self, *, max_inflight=None, max_bucket_entries=None,
                 credential_rpm=120, owner_rpm=None, global_rpm=None,
                 protocol_cooldown_seconds=60, clock: Callable[[], float] = time.monotonic):
        self._lock = threading.Lock()
        self._handle: int = int(_rust_bridge.call('poll_admission_create')['handle'])
        self._leases: dict[str, BrowserPollLease] = {}

    def __del__(self) -> None:
        h = getattr(self, '_handle', 0)
        bridge = _rust_bridge
        if h and bridge is not None:
            bridge.queue_drop('poll_admission_drop', {'handle': h})

    def enter(self, *, credential: object, peer: object = '',
              reported_protocol_version: object = 0):
        res = _rust_bridge.call('poll_admission_enter', {
            'handle': self._handle,
            'credential': '' if credential is None else str(credential),
        })
        lease = BrowserPollLease(
            credential_fingerprint=str(res['state']),
            identity=str(res['identity']),
        )
        with self._lock:
            self._leases[lease.identity] = lease
        return BrowserPollAdmissionDecision(True), lease

    def admit_owner(self, lease, *, owner_user_id):
        with self._lock:
            if self._leases.get(lease.identity) is not lease:
                res = _rust_bridge.call('poll_admission_admit_owner', {
                    'handle': self._handle,
                    'identity': '',
                    'owner_user_id': '' if owner_user_id is None else str(owner_user_id),
                })
                return BrowserPollAdmissionDecision(True)
            res = _rust_bridge.call('poll_admission_admit_owner', {
                'handle': self._handle,
                'identity': lease.identity,
                'owner_user_id': '' if owner_user_id is None else str(owner_user_id),
            })
            lease.owner_user_id = str(res['owner_user_id'])
        return BrowserPollAdmissionDecision(True)

    def note_protocol_rejection(self, *, credential, client_protocol_version=0):
        return None

    def release(self, lease):
        if lease is None:
            return
        with self._lock:
            if lease.released:
                return
            if self._leases.get(lease.identity) is not lease:
                raise RuntimeError('Browser poll lease belongs to another controller')
            _rust_bridge.call('poll_admission_release', {
                'handle': self._handle, 'identity': lease.identity,
            })
            self._leases.pop(lease.identity, None)
            lease.released = True

    def snapshot(self):
        return _rust_bridge.call('poll_admission_snapshot', {'handle': self._handle})


_controller_lock = threading.Lock()
_controller: BrowserPollAdmission | None = None


def browser_poll_admission() -> BrowserPollAdmission:
    global _controller
    with _controller_lock:
        if _controller is None:
            _controller = BrowserPollAdmission()
        return _controller


def reset_browser_poll_admission_for_tests(
    controller: BrowserPollAdmission | None = None,
) -> None:
    """Replace the process singleton; production callers never use this."""
    global _controller
    with _controller_lock:
        _controller = controller


__all__ = [
    'BrowserPollAdmission',
    'BrowserPollAdmissionDecision',
    'BrowserPollLease',
    'browser_poll_admission',
    'reset_browser_poll_admission_for_tests',
]
