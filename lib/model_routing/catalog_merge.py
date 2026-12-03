"""Import missing catalog identities without rewriting owner Model settings.

Single-path pure-Rust authority via ``_rust_bridge``.
"""

from __future__ import annotations

from collections.abc import Mapping

from lib.model_routing._rust_bridge import call as _rust_call
from lib.model_routing._rust_bridge import sync_document_in_place as _sync_doc

from .domain import _extra_thinking_formats, _projection_inputs, _registered_dialects
from .registration import _pricing_model_ids


def defer_incomplete_discovered_models(incoming, *, existing_models):
    """Keep unverified new supplier identities pending outside the Model registry."""
    from .model_defaults import current_model_defaults

    models = incoming.get("models") if isinstance(incoming, Mapping) else ()
    updated = _rust_call("defer_incomplete_discovered_models", {
        "incoming": incoming,
        "existing_models": list(existing_models),
        **current_model_defaults().defaults_payload(),
        "extra_thinking_formats": _extra_thinking_formats(),
        **_projection_inputs(incoming),
        "pricing_model_ids": _pricing_model_ids(models or ()),
        "registered_dialects": _registered_dialects(),
    })
    _sync_doc(incoming, updated)


def merge_missing_catalog_entities(document, incoming):
    updated = _rust_call(
        "merge_missing_catalog_entities",
        {"document": document, "incoming": incoming},
    )
    _sync_doc(document, updated)
