"""Logical and provider-scoped selector resolution.

Single-path pure-Rust authority via ``_rust_bridge``.
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib.model_routing._rust_bridge import call as _rust_call

from .domain import (
    NativeModelSelection,
    _extra_thinking_formats,
    _selection_from_json,
    normalize_document,
)


def resolve_compatible_model(
    document: Mapping[str, Any],
    model_id: str,
    *,
    creator_id: str = "",
    preferred_provider_id: str = "",
) -> NativeModelSelection:
    """Resolve an OpenAI/Anthropic string plus Tofu creator/provider hints."""
    from .model_defaults import current_model_defaults

    defaults = current_model_defaults()
    raw = _rust_call(
        "resolve_compatible_model",
        {
            "document": document,
            "normalized": False,
            "model_id": str(model_id or ""),
            "creator_id": str(creator_id or ""),
            "preferred_provider_id": str(preferred_provider_id or ""),
            **defaults.defaults_payload(),
            "extra_thinking_formats": _extra_thinking_formats(),
        },
    )
    return _selection_from_json(raw)
