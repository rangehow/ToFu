"""Bounded runtime health with failure scope matching model-routing entities.

Single-path pure-Rust authority via ``_rust_bridge`` stateful health tables.
"""

from __future__ import annotations

from collections import OrderedDict
from dataclasses import dataclass
import threading
import time
from typing import Callable
import weakref

from lib.model_routing._rust_bridge import call as _rust_call
from lib.model_routing._rust_bridge import daemon_generation as _daemon_generation
from lib.model_routing._rust_bridge import queue_drop as _queue_drop

CREDENTIAL_SOURCE_UNAVAILABLE = "credential_source_unavailable"
MAX_OWNER_HEALTH_REGISTRIES = 1024


@dataclass(frozen=True, slots=True)
class HealthTarget:
    scope: str
    entity_id: str
    related_id: str = ""

    def to_payload(self) -> dict[str, str]:
        return {
            "scope": self.scope,
            "entity_id": self.entity_id,
            "related_id": self.related_id,
        }


def _drop_health_handle(handle: int, gen: int) -> None:
    _queue_drop("health_drop", handle, gen)


def classify_failure(
    *, status_code: int | None = None, kind: str = ""
) -> str:
    """Map one typed failure to its narrowest truthful health scope."""
    return str(
        _rust_call(
            "classify_failure",
            {"status_code": status_code, "kind": str(kind or "")},
        )
    )


def _candidate_ids(candidate) -> dict[str, str]:
    provider = getattr(candidate, "provider", None)
    return {
        "provider_id": str(provider["provider_id"]) if isinstance(provider, dict) else "",
        "deployment_id": str(candidate.deployment["deployment_id"]),
        "connection_id": str(candidate.connection["connection_id"]),
        "credential_id": str(candidate.credential["credential_id"]),
        "subscription_account_id": str(
            getattr(candidate, "subscription_account_id", "") or ""
        ),
    }


class RouteHealthRegistry:
    """Process-local bounded health table backed by a pure-Rust HealthTable handle."""

    def __init__(
        self,
        *,
        max_entries: int = 4096,
        ttl_seconds: float = 3600.0,
        clock: Callable[[], float] = time.monotonic,
    ) -> None:
        self._clock = clock
        self._lock = threading.RLock()
        self._finalizer: weakref.finalize | None = None
        self._handle: int = 0
        self._gen: int = -1
        res = _rust_call(
            "health_create",
            {"max_entries": int(max_entries), "ttl_seconds": float(ttl_seconds)},
        )
        self.max_entries = int(res["max_entries"])
        self.ttl_seconds = float(res["ttl_seconds"])
        self._bind_handle_locked(int(res["handle"]), _daemon_generation())

    def _bind_handle_locked(self, handle: int, gen: int) -> None:
        if self._finalizer is not None:
            self._finalizer.detach()
        self._handle = handle
        self._gen = gen
        self._finalizer = weakref.finalize(self, _drop_health_handle, handle, gen)

    def _ensure_handle_locked(self) -> int:
        if _daemon_generation() != self._gen or not self._handle:
            res = _rust_call(
                "health_create",
                {"max_entries": self.max_entries, "ttl_seconds": self.ttl_seconds},
            )
            self._bind_handle_locked(int(res["handle"]), _daemon_generation())
        return self._handle

    def _ensure_handle(self) -> int:
        with self._lock:
            return self._ensure_handle_locked()

    @staticmethod
    def target_for_failure(
        candidate,
        *,
        status_code: int | None = None,
        kind: str = "",
    ) -> HealthTarget:
        res = _rust_call(
            "target_for_failure",
            {
                **_candidate_ids(candidate),
                "status_code": status_code,
                "kind": str(kind or ""),
            },
        )
        return HealthTarget(
            scope=res["scope"],
            entity_id=res["entity_id"],
            related_id=res["related_id"],
        )

    def clear_failure(
        self, target: HealthTarget, *, reason_prefix: str = ""
    ) -> bool:
        """Drop one learned fact when fresh owner action supersedes it."""
        with self._lock:
            handle = self._ensure_handle_locked()
            return bool(
                _rust_call(
                    "health_clear_failure",
                    {
                        "handle": handle,
                        "target": target.to_payload(),
                        "reason_prefix": str(reason_prefix or ""),
                    },
                )
            )

    def record_failure(
        self,
        target: HealthTarget,
        *,
        reason: str,
        cooldown_seconds: float | None = None,
    ) -> None:
        """Learn one failure episode; only a repeat after its cooldown backs off."""
        now = float(self._clock())
        with self._lock:
            handle = self._ensure_handle_locked()
            _rust_call(
                "health_record_failure",
                {
                    "handle": handle,
                    "target": target.to_payload(),
                    "reason": str(reason or "failure"),
                    "cooldown_seconds": (
                        None if cooldown_seconds is None else float(cooldown_seconds)
                    ),
                    "now": now,
                },
            )

    def record_candidate_failure(
        self,
        candidate,
        *,
        status_code: int | None = None,
        kind: str = "",
        reason: str = "",
        cooldown_seconds: float | None = None,
    ) -> HealthTarget:
        target = self.target_for_failure(
            candidate, status_code=status_code, kind=kind
        )
        self.record_failure(
            target,
            reason=reason or kind or str(status_code or "failure"),
            cooldown_seconds=cooldown_seconds,
        )
        return target

    def record_success(self, candidate) -> None:
        """Clear only the exact successful path; unrelated faults survive."""
        with self._lock:
            handle = self._ensure_handle_locked()
            _rust_call(
                "health_record_success",
                {"handle": handle, **_candidate_ids(candidate)},
            )

    def clear_target(self, target: HealthTarget) -> None:
        """Forget one entity after it was proven healthy again."""
        with self._lock:
            handle = self._ensure_handle_locked()
            _rust_call(
                "health_clear_target",
                {"handle": handle, "target": target.to_payload()},
            )

    def target_unavailable(self, target: HealthTarget) -> bool:
        """Whether one entity is still inside its learned cooldown."""
        now = float(self._clock())
        with self._lock:
            handle = self._ensure_handle_locked()
            return bool(
                _rust_call(
                    "health_target_unavailable",
                    {
                        "handle": handle,
                        "target": target.to_payload(),
                        "now": now,
                    },
                )
            )

    def candidate_state(self, candidate) -> tuple[bool, float, list[str]]:
        now = float(self._clock())
        with self._lock:
            handle = self._ensure_handle_locked()
            res = _rust_call(
                "health_candidate_state",
                {"handle": handle, **_candidate_ids(candidate), "now": now},
            )
            return (bool(res[0]), float(res[1]), list(res[2]))

    def snapshot(self, *, limit: int = 256) -> dict:
        now = float(self._clock())
        with self._lock:
            handle = self._ensure_handle_locked()
            return dict(
                _rust_call(
                    "health_snapshot",
                    {"handle": handle, "limit": int(limit), "now": now},
                )
            )


_owner_registries: OrderedDict[tuple[int, str], RouteHealthRegistry] = OrderedDict()
_owner_registries_lock = threading.Lock()


def _owner_registry_key(owner_user_id: int, tenant_id: str | None) -> tuple[int, str]:
    from lib.identity import require_user_id

    return (
        require_user_id(owner_user_id, context="route health owner"),
        str(tenant_id or "").strip(),
    )


def owner_health_registry(
    owner_user_id: int, tenant_id: str | None = ""
) -> RouteHealthRegistry:
    """Return one owner's process-local route health, creating it on demand."""
    key = _owner_registry_key(owner_user_id, tenant_id)
    with _owner_registries_lock:
        registry = _owner_registries.get(key)
        if registry is None:
            registry = _owner_registries[key] = RouteHealthRegistry()
            while len(_owner_registries) > MAX_OWNER_HEALTH_REGISTRIES:
                _owner_registries.popitem(last=False)
        else:
            _owner_registries.move_to_end(key)
        return registry


def existing_owner_health_registry(
    owner_user_id: int, tenant_id: str | None = ""
) -> RouteHealthRegistry | None:
    """Read-only lookup: probing health never allocates an owner table."""
    key = _owner_registry_key(owner_user_id, tenant_id)
    with _owner_registries_lock:
        registry = _owner_registries.get(key)
        if registry is not None:
            _owner_registries.move_to_end(key)
        return registry


def owner_health_learned() -> bool:
    """Cheap hot-path guard: False until any owner recorded route health."""
    return bool(_owner_registries)


def reset_owner_health_registries() -> None:
    """Forget every learned owner table (process restart equivalent)."""
    with _owner_registries_lock:
        _owner_registries.clear()


__all__ = [
    "CREDENTIAL_SOURCE_UNAVAILABLE",
    "HealthTarget",
    "MAX_OWNER_HEALTH_REGISTRIES",
    "RouteHealthRegistry",
    "classify_failure",
    "existing_owner_health_registry",
    "owner_health_learned",
    "owner_health_registry",
    "reset_owner_health_registries",
]
