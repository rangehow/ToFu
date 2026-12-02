"""Bounded, secret-free route diagnostics and historical route projection.

Single-path pure-Rust authority via ``_rust_bridge``.
"""

from __future__ import annotations

from dataclasses import dataclass, field
import time
from typing import Any

from lib.model_routing._rust_bridge import call as _rust_call

from .candidate_compiler import RouteCandidate
from .domain import NativeModelSelection


def _bounded_text(value: object, maximum: int = 256) -> str:
    return str(value or "")[:maximum]


@dataclass(slots=True)
class RouteSnapshotBuilder:
    selection: NativeModelSelection
    transitions: list[dict[str, Any]] = field(default_factory=list)
    degradation_reasons: list[str] = field(default_factory=list)

    def record_transition(
        self,
        *,
        source: RouteCandidate | None,
        target: RouteCandidate,
        reason: str,
        kind: str,
    ) -> None:
        if len(self.transitions) >= 32:
            return
        self.transitions.append(
            {
                "kind": (
                    kind
                    if kind in {"provider_failover", "model_fallback", "initial"}
                    else "provider_failover"
                ),
                "from": (
                    None
                    if source is None
                    else {
                        "provider_id": source.provider_id,
                        "offering_id": source.offering["offering_id"],
                        "deployment_id": source.deployment["deployment_id"],
                    }
                ),
                "to": {
                    "provider_id": target.provider_id,
                    "offering_id": target.offering["offering_id"],
                    "deployment_id": target.deployment["deployment_id"],
                },
                "reason": _bounded_text(reason),
            }
        )

    def record_degradation(self, reason: str) -> None:
        if len(self.degradation_reasons) < 16:
            self.degradation_reasons.append(_bounded_text(reason))

    def finalize(self, candidate: RouteCandidate) -> dict[str, Any]:
        selected_model = (
            self.selection.model.public_dict()
            if self.selection.model is not None
            else None
        )
        provider_scoped = (
            self.selection.provider_offering.public_dict()
            if self.selection.provider_offering is not None
            else None
        )
        actual_model = (
            {
                "creator_id": candidate.model["creator_id"],
                "model_id": candidate.model["model_id"],
            }
            if candidate.model is not None
            else None
        )
        return dict(
            _rust_call(
                "finalize_route_snapshot",
                {
                    "selected_model": selected_model,
                    "provider_scoped_selection": provider_scoped,
                    "preferred_provider_id": self.selection.preferred_provider_id,
                    "actual_model": actual_model,
                    "provider_id": candidate.provider_id,
                    "offering_id": candidate.offering["offering_id"],
                    "deployment_id": candidate.deployment["deployment_id"],
                    "connection_id": candidate.connection["connection_id"],
                    "credential": {
                        "credential_id": candidate.credential["credential_id"],
                        "kind": candidate.credential["kind"],
                        "key_hint": candidate.credential.get("key_hint", ""),
                    },
                    "wire_model_id": candidate.deployment["wire_model_id"],
                    "transitions": self.transitions,
                    "degradation_reasons": self.degradation_reasons,
                    "recorded_at": time.time(),
                },
            )
        )


def legacy_route_snapshot(
    *, model_id: str = "", provider_id: str = "", route_id: str = ""
) -> dict[str, Any]:
    """Read projection for historical turns; it never mutates stored data."""
    return dict(
        _rust_call(
            "legacy_route_snapshot",
            {
                "model_id": str(model_id or ""),
                "provider_id": str(provider_id or ""),
                "route_id": str(route_id or ""),
            },
        )
    )
