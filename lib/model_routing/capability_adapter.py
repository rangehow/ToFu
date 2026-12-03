"""Owner-scoped routing adapter for non-chat model capabilities.

Capability route compilation and sorting delegate to pure Rust via ``_rust_bridge``.
"""

from __future__ import annotations

from dataclasses import dataclass, field
import time
from typing import Any, Mapping

from lib.model_info.media_facts import effective_media_profile
from lib.model_routing._rust_bridge import call as _rust_call

from .dispatch_adapter import RoutedSlotGroup, mint_routed_slot_group
from .domain import (
    ModelRoutingError,
    NativeModelSelection,
    _selection_from_json,
)
from .operations import OPENAI_OPERATION_PROTOCOLS, protocols_for_capability
from .repository import OwnerBoundary, RepositoryPort
from .routing import RouteCandidateCompiler, RoutePolicy, resolve_compatible_model

OPENAI_COMPATIBLE_PROTOCOLS = OPENAI_OPERATION_PROTOCOLS
OPENAI_CHAT_COMPATIBLE_PROTOCOLS = frozenset({*OPENAI_COMPATIBLE_PROTOCOLS, "openai_responses"})


def _execution_protocols(capability: str, requested: frozenset[str]) -> frozenset[str]:
    installed = protocols_for_capability(capability)
    return installed & requested if requested else installed


@dataclass(frozen=True, slots=True)
class CapabilityRoute:
    """One runnable Provider Offering projected without credential material."""

    selection: NativeModelSelection
    provider_id: str
    provider_name: str
    offering_id: str
    model_id: str
    display_name: str
    wire_model_id: str
    creator_id: str = ""
    media_profile: Mapping[str, object] | None = field(default=None, compare=False)

    def public_dict(self) -> dict[str, object]:
        row: dict[str, object] = {
            "model": self.model_id, "display_name": self.display_name,
            "available": True, "provider_id": self.provider_id,
            "provider_name": self.provider_name, "offering_id": self.offering_id,
        }
        if self.creator_id:
            row["creator_id"] = self.creator_id
        if self.media_profile:
            row["media_profile"] = dict(self.media_profile)
        return row


def _hydrate_route(row: Mapping[str, Any]) -> CapabilityRoute:
    model_row = row.get("model_row")
    return CapabilityRoute(
        selection=_selection_from_json(row["selection"]),
        provider_id=str(row["provider_id"]),
        provider_name=str(row["provider_name"]),
        offering_id=str(row["offering_id"]),
        model_id=str(row["model_id"]),
        display_name=str(row["display_name"]),
        wire_model_id=str(row["wire_model_id"]),
        creator_id=str(row.get("creator_id") or ""),
        media_profile=effective_media_profile(model_row) if isinstance(model_row, Mapping) else None,
    )


def _capability_routes(
    document: Mapping[str, object],
    capability: str,
    *,
    required_protocols: frozenset[str] = frozenset(),
    compiler: RouteCandidateCompiler | None = None,
) -> list[CapabilityRoute]:
    candidate_compiler = compiler or RouteCandidateCompiler(document)
    rows = _rust_call("compiler_capability_routes", {
        "handle": candidate_compiler._ensure_handle(),
        "capability": str(capability or ""),
        "required_protocols": sorted(required_protocols),
        "now": float(time.time()),
    })
    return [_hydrate_route(row) for row in rows]


def list_capability_routes(
    repository: RepositoryPort,
    boundary: OwnerBoundary,
    capability: str,
    *,
    required_protocols: frozenset[str] = frozenset(),
) -> list[CapabilityRoute]:
    """Return owner routes allowed by visible switches and authorization."""
    return _capability_routes(repository.get(boundary).document, capability, required_protocols=required_protocols)


def list_capability_route_groups(
    repository: RepositoryPort,
    boundary: OwnerBoundary,
    requirements: Mapping[str, frozenset[str]],
) -> dict[str, list[CapabilityRoute]]:
    """Evaluate several capabilities from one owner authority revision."""
    authority = repository.get(boundary)
    compiler = RouteCandidateCompiler(authority.document)
    groups = _rust_call("compiler_capability_route_groups", {
        "handle": compiler._ensure_handle(),
        "requirements": {cap: sorted(protos) for cap, protos in requirements.items()},
        "now": float(time.time()),
    })
    return {cap: [_hydrate_route(row) for row in rows] for cap, rows in groups.items()}


def mint_capability_slot_group(
    repository: RepositoryPort,
    boundary: OwnerBoundary,
    capability: str,
    *,
    prefer_model: str = "",
    preferred_provider_id: str = "",
    required_protocols: frozenset[str] = frozenset(),
    owner_tag: str = "",
    max_candidates: int | None = None,
) -> tuple[str, RoutedSlotGroup]:
    """Resolve one capability model and mint its isolated dispatcher group."""
    capability = str(capability or "").strip()
    executable_protocols = _execution_protocols(capability, required_protocols)
    if not executable_protocols:
        raise ModelRoutingError(
            "no installed operation binding satisfies the requested capability and protocol",
            kind="model_operation_unavailable", field="capability",
        )
    authority = repository.get(boundary)
    model_id, provider_id = str(prefer_model or "").strip(), str(preferred_provider_id or "").strip()
    if model_id:
        selection = resolve_compatible_model(authority.document, model_id, preferred_provider_id=provider_id)
    else:
        routes = _capability_routes(authority.document, capability, required_protocols=executable_protocols)
        if not routes:
            raise ModelRoutingError(
                f"no authorized, healthy {capability} Deployment satisfies the request",
                kind="model_route_unavailable",
            )
        selection, model_id = routes[0].selection, routes[0].model_id
    group = mint_routed_slot_group(
        repository, boundary, selection,
        policy=RoutePolicy(required_capabilities=frozenset({capability}), required_protocols=executable_protocols),
        owner_tag=owner_tag, max_candidates=max_candidates,
    )
    return model_id, group


__all__ = [
    "CapabilityRoute", "OPENAI_CHAT_COMPATIBLE_PROTOCOLS", "OPENAI_COMPATIBLE_PROTOCOLS",
    "list_capability_route_groups", "list_capability_routes", "mint_capability_slot_group",
]
