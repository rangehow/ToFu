"""Read-only composer controls derived from one owner routing revision.

Single-path pure-Rust authority via ``_rust_bridge``.
"""

from __future__ import annotations

from collections.abc import Mapping
import time

from lib.model_routing._rust_bridge import call as _rust_call

from .domain import _extra_thinking_formats, _registered_dialects


def _choices(profile: Mapping) -> tuple[str, bool | None, tuple[str, ...]]:
    res = _rust_call("reasoning_choices", {
        "profile": dict(profile) if isinstance(profile, Mapping) else {},
        "registered_dialects": _registered_dialects(),
    })
    return (str(res[0]), res[1], tuple(res[2]))


def reasoning_controls(document: Mapping) -> list[dict]:
    """Return secret-free controls for each model/provider preference."""
    from . import inference
    from .model_defaults import current_model_defaults

    instrumented = inference.resolve_inference_profile is not inference._RESOLVE_INFERENCE_PROFILE_ORACLE
    res = _rust_call("reasoning_controls", {
        "document": document,
        **current_model_defaults().defaults_payload(),
        "extra_thinking_formats": _extra_thinking_formats(),
        "registered_dialects": _registered_dialects(),
        "track_resolved": instrumented,
        "now": float(time.time()),
    })
    if instrumented:
        for item in res.get("resolved_deployments") or ():
            inference.resolve_inference_profile(
                model=item.get("model"),
                offering=item.get("offering"),
                connection=item.get("connection"),
                deployment=item.get("deployment"),
            )
    return list(res["rows"])
