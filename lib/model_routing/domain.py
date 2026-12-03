"""Canonical `tofu.model-routing/v2` entities and cross-reference validation.

Single-path pure-Rust authority via ``_rust_bridge``.
"""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from dataclasses import dataclass
import re
from typing import Any

from lib.model_info import release_date as _release_date
from lib.model_info.media_facts import maintained_media_facts as _maintained_media_facts
from lib.model_routing._rust_bridge import call as _rust_call
from lib.pricing import pricing_for_model as _pricing_for_model

CONTRACT_VERSION = "tofu.model-routing/v2"
MAX_ROUTE_SNAPSHOT_BYTES = 16 * 1024
ENTITY_COLLECTIONS = (
    "creators", "models", "providers", "provider_accesses",
    "connections", "credentials", "offerings", "deployments",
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
    def from_value(cls, value: Mapping[str, Any], *, field: str = "model") -> "ModelRef":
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
        raise ModelRoutingError(f"{field} must be 1..256 printable characters", field=field)
    return result


def _extra_thinking_formats() -> list[str]:
    try:
        from lib.llm_dispatch.slot import THINKING_FORMATS
        return sorted(str(fmt) for fmt in THINKING_FORMATS)
    except Exception:
        return []


def _registered_dialects() -> list[str]:
    try:
        from lib.llm_dispatch.provider_registry import all_dialects
        return sorted(str(k) for d in all_dialects() if (k := getattr(d, "key", "")))
    except Exception:
        return []


def _media_facts_for(models) -> list[list[Any]]:
    entries: list[list[Any]] = []
    seen: set[tuple[str, str]] = set()
    for m in models:
        if not isinstance(m, Mapping):
            continue
        c, mid = m.get("creator_id"), m.get("model_id")
        if isinstance(c, str) and isinstance(mid, str):
            key = (c.strip(), mid.strip())
            if key not in seen:
                seen.add(key)
                facts = _maintained_media_facts(*key)
                if facts is not None:
                    entries.append([key[0], key[1], facts])
    return entries


def _projection_inputs(document: Mapping[str, Any]) -> dict[str, Any]:
    raw_models = (document.get("models") or ()) if isinstance(document, Mapping) else ()
    model_ids = {
        m["model_id"].strip()
        for m in raw_models
        if isinstance(m, Mapping) and isinstance(m.get("model_id"), str) and m["model_id"].strip()
    }
    return {
        "release_dates": {mid: d for mid in model_ids if (d := _release_date(mid))},
        "official_pricing_rows": {
            mid: dict(r)
            for mid in model_ids
            if isinstance((r := _pricing_for_model(mid)), Mapping)
        },
        "media_facts": _media_facts_for(raw_models),
    }


def empty_document(*, revision: int = 0) -> dict[str, Any]:
    return dict(_rust_call("empty_document", {"revision": int(revision)}))


def _selection_from_json(raw: Mapping[str, Any]) -> NativeModelSelection:
    model_raw, po_raw = raw.get("model"), raw.get("provider_offering")
    return NativeModelSelection(
        model=ModelRef(model_raw["creator_id"], model_raw["model_id"]) if isinstance(model_raw, Mapping) else None,
        provider_offering=ProviderOfferingRef(po_raw["provider_id"], po_raw["offering_id"]) if isinstance(po_raw, Mapping) else None,
        preferred_provider_id=str(raw.get("preferred_provider_id") or ""),
    )


def parse_native_model_selection(payload: Mapping[str, Any]) -> NativeModelSelection:
    """Parse the only two native v2 model reference forms."""
    return _selection_from_json(_rust_call("parse_native_model_selection", {"payload": payload}))


def normalize_document(raw: Mapping[str, Any], *, revision: int | None = None) -> dict[str, Any]:
    """Validate and canonicalize one complete `tofu.model-routing/v2` aggregate."""
    from .model_defaults import current_model_defaults

    return dict(_rust_call("normalize_document", {
        "document": raw,
        "revision": revision,
        **current_model_defaults().defaults_payload(),
        "extra_thinking_formats": _extra_thinking_formats(),
    }))


def public_projection(document: Mapping[str, Any]) -> dict[str, Any]:
    """Return the validated credential-metadata document with read-boundary projections."""
    from .model_defaults import current_model_defaults

    return dict(_rust_call("public_projection", {
        "document": document,
        **current_model_defaults().defaults_payload(),
        "extra_thinking_formats": _extra_thinking_formats(),
        **_projection_inputs(document),
    }))


__all__ = [
    "CONTRACT_VERSION", "ENTITY_COLLECTIONS", "MAX_ROUTE_SNAPSHOT_BYTES",
    "ModelRef", "ModelRoutingError", "NativeModelSelection", "ProviderOfferingRef",
    "empty_document", "normalize_document", "parse_native_model_selection", "public_projection",
]
