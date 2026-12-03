"""Model registration admission shared by Settings and provider bundle writes.

Single-path pure-Rust authority via ``_rust_bridge``.
"""

from __future__ import annotations

from collections.abc import Mapping

from lib.model_routing._rust_bridge import call as _rust_call

from .domain import (
    _extra_thinking_formats,
    _media_facts_for,
    _projection_inputs,
    _registered_dialects,
)

REGISTRATION_FACT_FIELDS = frozenset({
    "release_date", "list_pricing", "inference_profile",
    "capabilities", "context_window", "media_pricing", "media_profile",
})


def _pricing_model_ids(models) -> list[str]:
    from lib.pricing import MODEL_PRICING

    found: set[str] = set()
    for row in models:
        if isinstance(row, Mapping) and isinstance(row.get("model_id"), str):
            mid = row["model_id"]
            if mid in MODEL_PRICING:
                found.add(mid)
            trimmed = mid.strip()
            if trimmed in MODEL_PRICING:
                found.add(trimmed)
    return sorted(found)


def validate_registration_metadata(model: dict) -> None:
    _rust_call("validate_registration_metadata", {"model": model})


def _valid_price(price) -> bool:
    return bool(_rust_call("valid_price", {"price": price}))


def registration_missing_fields(model: dict) -> list[str]:
    """Assess a public Model, including rule-derived facts, without guessing."""
    from .model_defaults import current_model_defaults

    return list(_rust_call("registration_missing_fields", {
        "model": model,
        **current_model_defaults().defaults_payload(),
        "pricing_model_ids": _pricing_model_ids((model,)),
        "media_facts": _media_facts_for((model,)),
        "registered_dialects": _registered_dialects(),
    }))


def prepare_registration_document(document: dict, *, previous: dict) -> dict:
    """Single admission path used by both repositories and every caller."""
    from .model_defaults import current_model_defaults

    models = document.get("models") if isinstance(document, Mapping) else ()
    return dict(_rust_call("prepare_registration_document", {
        "document": document,
        "previous": previous,
        **current_model_defaults().defaults_payload(),
        "extra_thinking_formats": _extra_thinking_formats(),
        **_projection_inputs(document),
        "pricing_model_ids": _pricing_model_ids(models or ()),
        "registered_dialects": _registered_dialects(),
    }))


def model_registration_ready(model: dict) -> bool:
    """Legacy unmarked rows remain a migration seam; marked rows fail closed."""
    return bool(_rust_call("model_registration_ready", {"model": model}))
