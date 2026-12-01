"""Compile one authenticated provider probe into a model-routing v2 draft.

Single-path pure-Rust authority via ``_rust_bridge``.
"""

from __future__ import annotations

from collections.abc import Iterable, Mapping, Sequence
from typing import Any

from lib.model_routing._rust_bridge import call as _rust_call

from .domain import ModelRoutingError

DISCOVERY_RETAINED_MODEL_COUNT = 512


def listed_model_count(models: Iterable[object]) -> int:
    """Number of distinct model ids a discovery listing offers."""
    return int(_rust_call("listed_model_count", {"models": list(models)}))


def retain_discovered_models(
    models: Sequence[Mapping[str, Any]],
    *,
    official_directory: Sequence[Mapping[str, Any]] = (),
    keep_model_ids: Iterable[str] = (),
) -> list[Mapping[str, Any]]:
    """Choose the listing rows a newly created provider imports."""
    return list(
        _rust_call(
            "retain_discovered_models",
            {
                "models": list(models),
                "official_directory": list(official_directory),
                "keep_model_ids": [str(m) for m in keep_model_ids],
            },
        )
    )


def discovered_provider_id(brand: object, base_url: object) -> str:
    """Return a stable endpoint identity without exposing the URL in an ID."""
    return str(
        _rust_call(
            "discovered_provider_id",
            {"brand": str(brand or ""), "base_url": str(base_url or "")},
        )
    )


def build_discovered_provider_bundle(
    *,
    provider_id: str,
    display_name: str,
    brand: str,
    base_url: str,
    models: Sequence[Mapping[str, Any]],
    protocol: str = "openai",
    official_directory: Sequence[Mapping[str, Any]] = (),
    keep_model_ids: Iterable[str] = (),
) -> dict[str, Any]:
    """Build a secret-free ProviderAccess creation payload from probe facts."""
    if not isinstance(models, Sequence) or isinstance(models, (str, bytes)):
        raise ModelRoutingError(
            "models must be an array",
            kind="discovered_provider_invalid",
            field="models",
        )
    from lib.model_info.catalog_supply import eligible_catalog_rows

    filtered_models = eligible_catalog_rows(models)
    return dict(
        _rust_call(
            "build_discovered_provider_bundle",
            {
                "provider_id": provider_id,
                "display_name": display_name,
                "brand": brand,
                "base_url": base_url,
                "models": list(filtered_models),
                "protocol": protocol,
                "official_directory": list(official_directory),
                "keep_model_ids": [str(m) for m in keep_model_ids],
            },
        )
    )


__all__ = [
    "DISCOVERY_RETAINED_MODEL_COUNT",
    "build_discovered_provider_bundle",
    "discovered_provider_id",
    "listed_model_count",
    "retain_discovered_models",
]
