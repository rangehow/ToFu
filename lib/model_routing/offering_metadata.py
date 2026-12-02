"""Materialize declared Model inheritance inside the owner routing aggregate.

Single-path pure-Rust authority via ``_rust_bridge``.
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib.model_routing._rust_bridge import call as _rust_call

MODEL_METADATA_FIELDS = ("capabilities", "context_window")
# Admission budget for an unbound ID-only listing, never a provider claim.
UNKNOWN_CONTEXT_ADMISSION_BUDGET = 32_768


def declared_context_window(row: Mapping[str, Any]) -> int | None:
    """Accept only explicit positive catalog values, never model-name guesses."""
    return _rust_call("declared_context_window", {"row": dict(row)})


def discovery_context_budget(row: Mapping[str, Any]) -> int:
    """Use a declared/inherited window, otherwise a bounded pending budget."""
    return int(_rust_call("discovery_context_budget", {"row": dict(row)}))


def inherited_model_fields(offering: Mapping[str, Any]) -> list[str]:
    return list(_rust_call("inherited_model_fields", {"offering": dict(offering)}))


def apply_inherited_model_fields(
    offering: dict[str, Any],
    model: Mapping[str, Any] | None,
) -> None:
    """Resolve marked fields only; explicit provider differences are untouched."""
    updated = _rust_call(
        "apply_inherited_model_fields",
        {
            "offering": dict(offering),
            "model": None if model is None else dict(model),
        },
    )
    if "inherited_model_fields" in updated:
        offering["inherited_model_fields"] = updated["inherited_model_fields"]
    for key in MODEL_METADATA_FIELDS:
        if key in updated:
            offering[key] = updated[key]
