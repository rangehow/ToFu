"""Freshness-preserving burst query for authoritative conversation snapshots."""

from __future__ import annotations

from collections.abc import Callable, Mapping
from dataclasses import dataclass, field
import threading
import time
from typing import Any

from lib.burst_read_coalescer import BurstReadCoalescer
from lib.conversation_sync import _rust_bridge as _rb
from lib.log import get_logger
from runtime_guards import resolve_resource_budget

_MAX_ACTIVE_GATHERS = 256
_DEFAULT_ACTIVE_GATHERS = resolve_resource_budget("TOFU_STORAGE_RPC_CAPACITY", maximum=_MAX_ACTIVE_GATHERS)
_DEFAULT_GATHER_SECONDS, _MAX_GATHER_SECONDS, _MAX_SHARED_REPRESENTATIONS = 0.008, 0.100, 4
logger = get_logger(__name__)
_sp = _rb.op("sync_protocol")


@dataclass(frozen=True, slots=True)
class _SnapshotQueryKey:
    user_id: int
    conversation_id: str
    turn_limit: int | None
    include_artifact_hint: bool
    max_projection_bytes: int = 0


@dataclass(slots=True)
class _SharedSnapshotAuthority:
    value: dict[str, Any]
    _view_lock: threading.Lock = field(default_factory=threading.Lock)
    _views: list[tuple[str, Callable[..., dict[str, Any]], tuple[tuple[str, Any], ...], dict[str, Any]]] = field(default_factory=list)

    def representation(self, name: str, project: Callable[..., dict[str, Any]] | None, project_kwargs: Mapping[str, Any] | None = None) -> dict[str, Any]:
        normalized = tuple(sorted((project_kwargs or {}).items()))
        if _sp("validate_snapshot_view_request", name=name, has_projector=project is not None, has_kwargs=bool(normalized)):
            return self.value
        assert project is not None
        with self._view_lock:
            for e_name, e_proj, e_kw, e_val in self._views:
                if e_name == name and e_proj is project and e_kw == normalized:
                    return e_val
            projected = project(self.value, **dict(normalized))
            if not isinstance(projected, dict):
                raise TypeError("Snapshot projector must return an object")
            if len(self._views) < _MAX_SHARED_REPRESENTATIONS:
                self._views.append((name, project, normalized, projected))
            return projected


class ConversationSnapshotQuery:
    """Share one pre-read authority projection and isolate every participant."""

    def __init__(
        self, loader: Callable[..., dict[str, Any]], *,
        max_active_gathers: int = _DEFAULT_ACTIVE_GATHERS,
        gather_seconds: float = _DEFAULT_GATHER_SECONDS,
        wait_for_arrivals: Callable[[float], None] = time.sleep,
    ) -> None:
        self._loader, self._max_active_gathers = loader, max_active_gathers
        self._coalescer = BurstReadCoalescer[_SnapshotQueryKey, _SharedSnapshotAuthority](
            max_active_gathers=max_active_gathers, gather_seconds=gather_seconds,
            wait_for_arrivals=wait_for_arrivals, observe_bypass=self._observe_bypass,
        )

    def _observe_bypass(self, bypassed: int) -> None:
        if bypassed & (bypassed - 1) == 0:
            logger.warning("[ConversationSnapshot] gather capacity=%d bypassed_total=%d", self._max_active_gathers, bypassed)

    def read(
        self, conversation_id: str, user_id: int, *, push_withheld: bool,
        representation: str = "full", project_representation: Callable[..., dict[str, Any]] | None = None,
        project_representation_kwargs: Mapping[str, Any] | None = None,
        turn_limit: int | None = None, include_artifact_hint: bool = False, max_projection_bytes: int = 0,
    ) -> dict[str, Any]:
        key = _SnapshotQueryKey(user_id, conversation_id, turn_limit, bool(include_artifact_hint), max_projection_bytes)
        def load() -> dict[str, Any]:
            if max_projection_bytes:
                return self._loader(conversation_id, user_id, turn_limit, include_artifact_hint=include_artifact_hint, max_projection_bytes=max_projection_bytes)
            if include_artifact_hint:
                return self._loader(conversation_id, user_id, turn_limit, include_artifact_hint=True)
            return self._loader(conversation_id, user_id) if turn_limit is None else self._loader(conversation_id, user_id, turn_limit)
        authority = self._coalescer.run(key, lambda: _SharedSnapshotAuthority(load()))
        return {**authority.representation(representation, project_representation, project_representation_kwargs), "pushWithheld": bool(push_withheld)}

    def snapshot(self) -> dict[str, int]:
        snap = self._coalescer.snapshot()
        snap["backingSnapshots"] = snap.pop("backingReads")
        return snap


__all__ = ["ConversationSnapshotQuery"]
