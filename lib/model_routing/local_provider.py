"""Owner-scoped local endpoint registration for model-routing v2.

Bundle building and identifier validation delegate to pure Rust via ``_rust_bridge``.
"""

from __future__ import annotations

from typing import Any, Mapping, Sequence

from lib.model_routing._rust_bridge import call as _rust_call

from .managed_provider import (
    ManagedProviderMutation, connection_urls, delete_managed_provider, replace_managed_provider,
)
from .repository import OwnerBoundary, RepositoryPort

LocalProviderMutation = ManagedProviderMutation


def _identifier(value: object, *, field: str) -> str:
    return str(_rust_call("validate_local_provider_id", {"value": value, "field": field}))


def build_local_provider_bundle(
    *, provider_id: str, display_name: str, base_url: str, models: Sequence[Mapping[str, Any]],
) -> dict[str, list[dict[str, Any]]]:
    """Build one complete, secret-free ProviderAccess aggregate fragment."""
    return dict(_rust_call("build_local_provider_bundle", {
        "provider_id": provider_id,
        "display_name": display_name,
        "base_url": base_url,
        "models": list(models) if isinstance(models, Sequence) and not isinstance(models, (str, bytes)) else models,
    }))


def upsert_local_provider(
    repository: RepositoryPort, boundary: OwnerBoundary, *,
    provider_id: str, display_name: str, base_url: str,
    models: Sequence[Mapping[str, Any]], require_unclaimed_connection: bool = False,
) -> LocalProviderMutation:
    """Create or replace one deterministic local ProviderAccess bundle."""
    bundle = build_local_provider_bundle(provider_id=provider_id, display_name=display_name, base_url=base_url, models=models)
    return replace_managed_provider(repository, boundary, provider_id=provider_id, bundle=bundle, require_unclaimed_connection=require_unclaimed_connection)


def delete_local_provider(repository: RepositoryPort, boundary: OwnerBoundary, *, provider_id: str) -> LocalProviderMutation:
    """Delete one provider and only its owned access resources."""
    return delete_managed_provider(repository, boundary, provider_id=_identifier(provider_id, field="provider_id"))


__all__ = ["LocalProviderMutation", "build_local_provider_bundle", "connection_urls", "delete_local_provider", "upsert_local_provider"]
