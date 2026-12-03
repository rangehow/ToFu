"""Declared inference capabilities: validation, metadata import and route resolution.

Single-path pure-Rust authority via ``_rust_bridge``.
"""

from __future__ import annotations

from collections.abc import Mapping

from lib.model_routing._rust_bridge import call as _rust_call


def _has_non_json_container(v) -> bool:
    if isinstance(v, dict):
        return any(not isinstance(k, str) or _has_non_json_container(x) for k, x in v.items())
    if isinstance(v, list):
        return any(_has_non_json_container(x) for x in v)
    return isinstance(v, (tuple, set, frozenset, Mapping))


def validate_inference_profile(value, *, field: str = "inference_profile") -> dict:
    """Validate without coercion, then detach; reject inconsistent numeric bounds."""
    if not isinstance(value, dict) or _has_non_json_container(value):
        from .domain import ModelRoutingError
        raise ModelRoutingError(f"{field}: invalid inference profile", field=field)
    return dict(_rust_call("validate_inference_profile", {"value": value, "field": str(field)}))


def profile_from_metadata(row, *, source: str = "configured") -> dict:
    """Import explicit profiles and declared catalog efforts, never name guesses."""
    return dict(_rust_call("profile_from_metadata", {"row": dict(row), "source": str(source)})) if isinstance(row, Mapping) else {}


def resolve_inference_profile(*, model=None, offering=None, connection=None, deployment=None) -> dict:
    """Most-specific declared subfields win; explicit unsupported clears enables."""
    return dict(_rust_call("resolve_inference_profile", {
        "model": dict(model) if isinstance(model, Mapping) else None,
        "offering": dict(offering) if isinstance(offering, Mapping) else None,
        "connection": dict(connection) if isinstance(connection, Mapping) else None,
        "deployment": dict(deployment) if isinstance(deployment, Mapping) else None,
    }))


_RESOLVE_INFERENCE_PROFILE_ORACLE = resolve_inference_profile


def candidate_inference_metadata(candidate) -> dict:
    """Identical protocol/profile propagation for pooled and request-scoped slots."""
    model = getattr(candidate, "model", None)
    offering = getattr(candidate, "offering", None)
    connection = getattr(candidate, "connection", None)
    deployment = getattr(candidate, "deployment", None)
    if resolve_inference_profile is not _RESOLVE_INFERENCE_PROFILE_ORACLE:
        bound = {k: dict(v or {}, inference_profile=profile_from_metadata(v)) for k, v in (("model", model), ("offering", offering), ("connection", connection), ("deployment", deployment))}
        profile = resolve_inference_profile(**bound)
        profile.setdefault("reasoning", {}).setdefault("support", "unknown")
        windows = [int(w["context_window"]) for w in (offering, model or offering) if (w or {}).get("context_window") is not None]
        return {
            "context_window": min(windows) if windows else None,
            "inference_profile": profile,
            "thinking_format": profile.get("reasoning", {}).get("wire_format", "") or str((connection or {}).get("thinking_format") or ""),
            "responses_profile": profile.get("responses", {}).get("feature_profile", ""),
        }
    return dict(_rust_call("candidate_inference_metadata", {
        "model": model, "offering": offering, "connection": connection, "deployment": deployment,
    }))
