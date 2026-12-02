"""Bound overlapping browser snapshot reads by owner, page, and conversation.

Admission state, SHA-256 identity hashing, generation leases, and bounded
counters execute in `packages/tofu-conversation-sync`.
"""

from __future__ import annotations

from dataclasses import dataclass
import threading

from lib.conversation_sync import _rust_bridge as _rb
from lib.log import get_logger
from runtime_guards import resolve_resource_budget

_MAX_ACTIVE_SNAPSHOTS = 256
logger = get_logger(__name__)


@dataclass(frozen=True, slots=True)
class SnapshotAdmissionLease:
    """Opaque ownership token for one tracked snapshot request."""

    identity_digest: bytes
    generation: int


@dataclass(frozen=True, slots=True)
class SnapshotAdmissionDecision:
    """One route-facing decision; allowed capacity bypasses have no lease."""

    allowed: bool
    reason: str
    lease: SnapshotAdmissionLease | None = None


class ConversationSnapshotAdmission:
    """Reject only overlapping snapshots from the same authenticated page."""

    def __init__(self, *, max_active: int | None = None) -> None:
        resolved = (
            resolve_resource_budget(
                "TOFU_STORAGE_RPC_CAPACITY", maximum=_MAX_ACTIVE_SNAPSHOTS,
            )
            if max_active is None else int(max_active)
        )
        self.max_active = max(1, min(_MAX_ACTIVE_SNAPSHOTS, resolved))
        self._lock = threading.Lock()
        self._epoch = -1
        self._reg_id = 0

    def _ensure_registry(self) -> int:
        epoch = _rb.daemon_epoch()
        if self._epoch != epoch or not self._reg_id:
            created = _rb.call("snapshot_admission", {
                "action": "create", "max_active": self.max_active,
            })
            self._reg_id = int(created["id"])
            self._epoch = _rb.daemon_epoch()
        return self._reg_id

    @staticmethod
    def _identity_digest(
        *, user_id: int, conversation_id: str, page_id: str, representation: str,
    ) -> bytes:
        hex_digest = _rb.call("snapshot_admission", {
            "action": "identity_digest",
            "user_id": int(user_id),
            "conversation_id": str(conversation_id),
            "page_id": str(page_id),
            "representation": str(representation),
        })
        return bytes.fromhex(hex_digest)

    def enter(
        self, *, user_id: int, conversation_id: str, page_id: str, representation: str,
    ) -> SnapshotAdmissionDecision:
        with self._lock:
            res = _rb.call("snapshot_admission", {
                "action": "enter",
                "id": self._ensure_registry(),
                "user_id": int(user_id),
                "conversation_id": str(conversation_id),
                "page_id": str(page_id),
                "representation": str(representation),
            })
        if res["shouldLog"]:
            logger.warning(
                "[ConversationSnapshotAdmission] rejected overlapping "
                "snapshot count=%d active=%d",
                res["rejectionCount"], res["activeCount"],
            )
        lease_raw = res["lease"]
        lease = (
            SnapshotAdmissionLease(
                bytes.fromhex(lease_raw["identityHex"]), int(lease_raw["generation"])
            )
            if lease_raw is not None else None
        )
        return SnapshotAdmissionDecision(
            allowed=bool(res["allowed"]), reason=res["reason"], lease=lease,
        )

    def release(self, lease: SnapshotAdmissionLease | None) -> None:
        if lease is None:
            return
        with self._lock:
            if not self._reg_id or self._epoch != _rb.daemon_epoch():
                return
            _rb.call("snapshot_admission", {
                "action": "release",
                "id": self._reg_id,
                "identity_hex": lease.identity_digest.hex(),
                "generation": int(lease.generation),
            })

    def active_count(self) -> int:
        with self._lock:
            if not self._reg_id or self._epoch != _rb.daemon_epoch():
                return 0
            return int(_rb.call("snapshot_admission", {
                "action": "active_count", "id": self._reg_id,
            }))

    def snapshot(self) -> dict[str, int]:
        with self._lock:
            return dict(_rb.call("snapshot_admission", {
                "action": "snapshot", "id": self._ensure_registry(),
            }))


snapshot_admission = ConversationSnapshotAdmission()

__all__ = [
    "ConversationSnapshotAdmission",
    "SnapshotAdmissionDecision",
    "SnapshotAdmissionLease",
    "snapshot_admission",
]
