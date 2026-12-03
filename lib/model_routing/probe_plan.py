"""Shared owner-scoped matrix planning for HTTP and scheduled probes.

Single-path pure-Rust authority via ``_rust_bridge``; secret materialization stays here.
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib.model_routing._rust_bridge import call as _rust_call

from .repository import ModelRoutingRepository, OwnerBoundary


def provider_bundle(document: Mapping[str, Any], provider_id: str) -> dict[str, Any] | None:
    return _rust_call("provider_bundle", {"document": dict(document), "provider_id": str(provider_id)})


def manual_probe_bundle(bundle: Mapping[str, Any], targets: list[Mapping[str, Any]]) -> dict[str, Any]:
    """Resolve draft names only against saved owner-scoped transport identities."""
    return dict(_rust_call("manual_probe_bundle", {"bundle": dict(bundle), "targets": targets}))


def validate_probe_scope(
    bundle: Mapping[str, Any],
    *,
    manual: bool,
    credential_indices: frozenset[int] | None = None,
    model_ids: frozenset[str] | None = None,
) -> None:
    """Reject empty or stale explicit scopes before cache adoption or secret reads."""
    _rust_call("validate_probe_scope", {
        "bundle": dict(bundle),
        "manual": bool(manual),
        "credential_indices": None if credential_indices is None else sorted(credential_indices),
        "model_ids": None if model_ids is None else sorted(model_ids),
    })


def matrix_probe_plan(
    repository: ModelRoutingRepository,
    boundary: OwnerBoundary,
    bundle: Mapping[str, Any],
    *,
    manual: bool = False,
    selected_credential_indices: frozenset[int] = frozenset(),
    selected_model_ids: frozenset[str] | None = None,
) -> dict[str, Any]:
    """Resolve one ProviderAccess bundle into engine probe inputs."""
    prep = _rust_call("probe_plan_prepare", {
        "bundle": dict(bundle),
        "manual": bool(manual),
        "selected_credential_indices": sorted(selected_credential_indices),
        "selected_model_ids": None if selected_model_ids is None else sorted(selected_model_ids),
    })
    from .dispatch_adapter import decode_credential_secret

    decoded_by_index: dict[str, list[Any]] = {}
    for index, reference, kind in prep["eligible"]:
        plaintext = repository.resolve_secret(boundary, reference) if reference else ""
        api_key, oauth, secret_headers = decode_credential_secret(plaintext, kind=str(kind))
        decoded_by_index[str(index)] = [api_key, oauth, dict(secret_headers or {})]
    return dict(_rust_call("probe_plan_build", {
        "bundle": dict(bundle),
        "manual": bool(manual),
        "decoded_by_index": decoded_by_index,
    }))
