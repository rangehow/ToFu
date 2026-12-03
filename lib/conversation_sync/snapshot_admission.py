"""Bound overlapping browser snapshot reads via Rust `SnapshotAdmissionRegistry`."""

from __future__ import annotations

from dataclasses import dataclass
import threading

from lib.conversation_sync import _rust_bridge as _rb
from lib.log import get_logger
from runtime_guards import resolve_resource_budget

_MAX_ACTIVE_SNAPSHOTS = 256
logger = get_logger(__name__)
_sa = _rb.op("snapshot_admission")


@dataclass(frozen=True, slots=True)
class SnapshotAdmissionLease:
    identity_digest: bytes
    generation: int


@dataclass(frozen=True, slots=True)
class SnapshotAdmissionDecision:
    allowed: bool
    reason: str
    lease: SnapshotAdmissionLease | None = None


class ConversationSnapshotAdmission:
    def __init__(self, *, max_active: int | None = None) -> None:
        resolved = resolve_resource_budget("TOFU_STORAGE_RPC_CAPACITY", maximum=_MAX_ACTIVE_SNAPSHOTS) if max_active is None else int(max_active)
        self.max_active = max(1, min(_MAX_ACTIVE_SNAPSHOTS, resolved))
        self._lock, self._epoch, self._reg_id = threading.Lock(), -1, 0

    def _ensure_registry(self) -> int:
        epoch = _rb.daemon_epoch()
        if self._epoch != epoch or not self._reg_id:
            self._reg_id = int(_sa("create", max_active=self.max_active)["id"])
            self._epoch = _rb.daemon_epoch()
        return self._reg_id

    @staticmethod
    def _identity_digest(*, user_id: int, conversation_id: str, page_id: str, representation: str) -> bytes:
        return bytes.fromhex(_sa("identity_digest", user_id=int(user_id), conversation_id=str(conversation_id), page_id=str(page_id), representation=str(representation)))

    def enter(self, *, user_id: int, conversation_id: str, page_id: str, representation: str) -> SnapshotAdmissionDecision:
        with self._lock:
            res = _sa("enter", id=self._ensure_registry(), user_id=int(user_id), conversation_id=str(conversation_id), page_id=str(page_id), representation=str(representation))
        if res["shouldLog"]:
            logger.warning("[ConversationSnapshotAdmission] rejected overlapping snapshot count=%d active=%d", res["rejectionCount"], res["activeCount"])
        raw = res["lease"]
        lease = SnapshotAdmissionLease(bytes.fromhex(raw["identityHex"]), int(raw["generation"])) if raw is not None else None
        return SnapshotAdmissionDecision(allowed=bool(res["allowed"]), reason=res["reason"], lease=lease)

    def release(self, lease: SnapshotAdmissionLease | None) -> None:
        if lease is None:
            return
        with self._lock:
            if self._reg_id and self._epoch == _rb.daemon_epoch():
                _sa("release", id=self._reg_id, identity_hex=lease.identity_digest.hex(), generation=int(lease.generation))

    def active_count(self) -> int:
        with self._lock:
            return int(_sa("active_count", id=self._reg_id)) if self._reg_id and self._epoch == _rb.daemon_epoch() else 0

    def snapshot(self) -> dict[str, int]:
        with self._lock:
            return dict(_sa("snapshot", id=self._ensure_registry()))


snapshot_admission = ConversationSnapshotAdmission()

__all__ = ["ConversationSnapshotAdmission", "SnapshotAdmissionDecision", "SnapshotAdmissionLease", "snapshot_admission"]
