"""Canonical `tofu.model-routing/v2` entities and cross-reference validation.

Single-path pure-Rust authority via ``_rust_bridge``.
"""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from dataclasses import dataclass
import re
from typing import Any

from lib.model_info import release_date as _release_date
from lib.model_info.capability_taxonomy import is_media_kind, model_kind
from lib.model_info.media_facts import (
    maintained_media_facts,
    media_pricing_unit_issues,
)
from lib.model_routing._rust_bridge import call as _rust_call
from lib.pricing import pricing_for_model as _pricing_for_model

CONTRACT_VERSION = "tofu.model-routing/v2"
MAX_ROUTE_SNAPSHOT_BYTES = 16 * 1024
ENTITY_COLLECTIONS = (
    "creators",
    "models",
    "providers",
    "provider_accesses",
    "connections",
    "credentials",
    "offerings",
    "deployments",
)

_CONTROL_CHARACTER = re.compile(r"[\x00-\x1f]")


class ModelRoutingError(ValueError):
    """Typed contract or selection failure safe for an API error envelope."""

    def __init__(
        self,
        message: str,
        *,
        kind: str = "model_routing_invalid",
        field: str = "",
        candidates: Sequence[Mapping[str, str]] | None = None,
    ) -> None:
        super().__init__(message)
        self.kind = kind
        self.field = field
        self.candidates = [dict(item) for item in (candidates or ())]


@dataclass(frozen=True, slots=True, order=True)
class ModelRef:
    creator_id: str
    model_id: str

    @classmethod
    def from_value(
        cls, value: Mapping[str, Any], *, field: str = "model"
    ) -> "ModelRef":
        if not isinstance(value, Mapping):
            raise ModelRoutingError(f"{field} must be an object", field=field)
        return cls(
            _identifier(value.get("creator_id"), f"{field}.creator_id"),
            _identifier(value.get("model_id"), f"{field}.model_id"),
        )

    def public_dict(self) -> dict[str, str]:
        return {"creator_id": self.creator_id, "model_id": self.model_id}


@dataclass(frozen=True, slots=True)
class ProviderOfferingRef:
    provider_id: str
    offering_id: str

    def public_dict(self) -> dict[str, str]:
        return {"provider_id": self.provider_id, "offering_id": self.offering_id}


@dataclass(frozen=True, slots=True)
class NativeModelSelection:
    model: ModelRef | None
    provider_offering: ProviderOfferingRef | None
    preferred_provider_id: str = ""


def _identifier(value: Any, field: str) -> str:
    if not isinstance(value, str):
        raise ModelRoutingError(f"{field} must be a string", field=field)
    result = value.strip()
    if not result or len(result) > 256 or _CONTROL_CHARACTER.search(result):
        raise ModelRoutingError(
            f"{field} must be 1..256 printable characters", field=field
        )
    return result


def _extra_thinking_formats() -> list[str]:
    try:
        from lib.llm_dispatch.slot import THINKING_FORMATS

        return sorted(str(fmt) for fmt in THINKING_FORMATS)
    except Exception:
        return []


def empty_document(*, revision: int = 0) -> dict[str, Any]:
    return dict(_rust_call("empty_document", {"revision": int(revision)}))


def _selection_from_json(raw: Mapping[str, Any]) -> NativeModelSelection:
    model_raw = raw.get("model")
    po_raw = raw.get("provider_offering")
    return NativeModelSelection(
        model=(
            ModelRef(model_raw["creator_id"], model_raw["model_id"])
            if isinstance(model_raw, Mapping)
            else None
        ),
        provider_offering=(
            ProviderOfferingRef(po_raw["provider_id"], po_raw["offering_id"])
            if isinstance(po_raw, Mapping)
            else None
        ),
        preferred_provider_id=str(raw.get("preferred_provider_id") or ""),
    )


def parse_native_model_selection(payload: Mapping[str, Any]) -> NativeModelSelection:
    """Parse the only two native v2 model reference forms."""
    raw = _rust_call("parse_native_model_selection", {"payload": payload})
    return _selection_from_json(raw)


def normalize_document(
    raw: Mapping[str, Any], *, revision: int | None = None
) -> dict[str, Any]:
    """Validate and canonicalize one complete `tofu.model-routing/v2` aggregate."""
    from .model_defaults import current_model_defaults

    defaults = current_model_defaults()
    return dict(
        _rust_call(
            "normalize_document",
            {
                "document": raw,
                "revision": revision,
                **defaults.defaults_payload(),
                "extra_thinking_formats": _extra_thinking_formats(),
            },
        )
    )


def _positive_list_pricing(pricing: object) -> bool:
    if not isinstance(pricing, Mapping):
        return False
    for field in ("input", "output"):
        try:
            if float(pricing.get(field) or 0) > 0:
                return True
        except (TypeError, ValueError):
            continue
    return False


def _official_pricing(model_id: str) -> dict[str, Any] | None:
    row = _pricing_for_model(model_id)
    if not isinstance(row, Mapping):
        return None
    try:
        input_price = float(row.get("input") or 0)
        output_price = float(row.get("output") or 0)
    except (TypeError, ValueError):
        return None
    if input_price <= 0 and output_price <= 0:
        return None
    pricing: dict[str, Any] = {
        "input": input_price,
        "output": output_price,
        "currency": "USD",
        "unit": "per_million_tokens",
    }
    try:
        cache_read_mul = float(row.get("cacheReadMul") or 0)
    except (TypeError, ValueError):
        cache_read_mul = 0.0
    if input_price > 0 and cache_read_mul > 0:
        pricing["cache_read"] = round(input_price * cache_read_mul, 6)
    return pricing


def public_projection(document: Mapping[str, Any]) -> dict[str, Any]:
    """Return the validated credential-metadata document with read-boundary projections."""
    projected = normalize_document(document)
    projected.pop("subscription_accounts", None)
    projected.pop("subscription_tiers", None)
    for model in projected["models"]:
        date = model.get("registration_metadata", {}).get("release_date") or _release_date(
            model["model_id"]
        )
        if date:
            model["release_date"] = date
        if not _positive_list_pricing(model.get("list_pricing")):
            official = _official_pricing(model["model_id"])
            if official is not None:
                model["official_pricing"] = official
        if not is_media_kind(model_kind(model["capabilities"])):
            continue
        media = maintained_media_facts(model["creator_id"], model["model_id"])
        if media is None:
            continue
        pricing = media.get("media_pricing")
        if (
            "media_pricing" not in model
            and pricing is not None
            and not media_pricing_unit_issues(pricing, model["capabilities"])
        ):
            model["official_media_pricing"] = pricing
        if "media_profile" not in model and "media_profile" in media:
            model["official_media_profile"] = media["media_profile"]
    return projected


__all__ = [
    "CONTRACT_VERSION",
    "ENTITY_COLLECTIONS",
    "MAX_ROUTE_SNAPSHOT_BYTES",
    "ModelRef",
    "ModelRoutingError",
    "NativeModelSelection",
    "ProviderOfferingRef",
    "empty_document",
    "normalize_document",
    "parse_native_model_selection",
    "public_projection",
]
