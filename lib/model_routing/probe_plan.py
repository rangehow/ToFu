"""Shared owner-scoped matrix planning for HTTP and scheduled probes.

Bundle extraction, manual-target validation, and probe-scope checks delegate
to pure Rust via ``_rust_bridge``; secret materialization stays here.
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib.model_routing._rust_bridge import call as _rust_call

from .domain import ModelRoutingError
from .repository import ModelRoutingRepository, OwnerBoundary


def provider_bundle(
    document: Mapping[str, Any], provider_id: str
) -> dict[str, Any] | None:
    return _rust_call(
        "provider_bundle",
        {"document": dict(document), "provider_id": str(provider_id)},
    )


def manual_probe_bundle(
    bundle: Mapping[str, Any], targets: list[Mapping[str, Any]]
) -> dict[str, Any]:
    """Resolve draft names only against saved owner-scoped transport identities."""
    return dict(
        _rust_call(
            "manual_probe_bundle",
            {"bundle": dict(bundle), "targets": targets},
        )
    )


def _probe_credential_eligible(
    credential: Mapping[str, Any], *, allow_disabled: bool
) -> bool:
    return allow_disabled or credential.get("enabled", True)


def validate_probe_scope(
    bundle: Mapping[str, Any],
    *,
    manual: bool,
    credential_indices: frozenset[int] | None = None,
    model_ids: frozenset[str] | None = None,
) -> None:
    """Reject empty or stale explicit scopes before cache adoption or secret reads."""
    _rust_call(
        "validate_probe_scope",
        {
            "bundle": dict(bundle),
            "manual": bool(manual),
            "credential_indices": (
                None if credential_indices is None else sorted(credential_indices)
            ),
            "model_ids": None if model_ids is None else sorted(model_ids),
        },
    )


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
    validate_probe_scope(
        bundle,
        manual=manual,
        model_ids=selected_model_ids,
        credential_indices=selected_credential_indices or None,
    )
    connections = [
        row
        for row in bundle["connections"]
        if (manual or row.get("enabled", True))
        and str(row.get("base_url") or "").strip()
    ]
    if not connections:
        raise ModelRoutingError(
            (
                "Configure a saved connection address before detecting."
                if manual
                else "provider access has no enabled connection with a base_url"
            ),
            kind="provider_probe_no_connection",
        )
    primary = connections[0]
    connections_by_id = {row["connection_id"]: row for row in connections}
    credentials = list(bundle["credentials"])
    eligible_indices = {
        index
        for index, row in enumerate(credentials)
        if _probe_credential_eligible(
            row, allow_disabled=manual and index in selected_credential_indices
        )
    }
    if not eligible_indices:
        raise ModelRoutingError(
            "provider access has no credentials to probe",
            kind="provider_probe_no_credentials",
        )
    api_keys: list[str] = []
    oauth_names: list[str] = []
    credential_contexts: list[dict[str, Any]] = []
    for index, credential in enumerate(credentials):
        if index not in eligible_indices:
            api_keys.append("")
            oauth_names.append("")
            credential_contexts.append(
                {
                    "enabled": False,
                    "oauth": "",
                    "extra_headers": {},
                }
            )
            continue
        reference = str(credential.get("secret_reference") or "")
        plaintext = ""
        if reference:
            plaintext = repository.resolve_secret(boundary, reference)
        from .dispatch_adapter import decode_credential_secret

        api_key, oauth, secret_headers = decode_credential_secret(
            plaintext, kind=str(credential.get("kind") or "api_key")
        )
        api_keys.append("oauth-managed" if oauth else api_key)
        oauth_names.append(oauth)
        credential_contexts.append({"oauth": oauth, "extra_headers": secret_headers})
    eligible_oauth_names = [
        name for index, name in enumerate(oauth_names) if index in eligible_indices
    ]
    oauth_mode = all(
        name and name == eligible_oauth_names[0] for name in eligible_oauth_names
    )
    wires_by_offering: dict[str, list[str]] = {}
    request_contexts: dict[str, dict[str, Any]] = {}
    for deployment in bundle["deployments"]:
        wire_id = str(deployment.get("wire_model_id") or "").strip()
        if not wire_id:
            continue
        connection = connections_by_id.get(deployment["connection_id"])
        if connection is not None:
            request_contexts[wire_id] = {
                "base_url": connection["base_url"],
                "protocol": connection.get("protocol") or "openai",
                "extra_headers": {
                    **dict(connection.get("extra_headers") or {}),
                    **dict(deployment.get("extra_headers") or {}),
                },
                "inference_profile": dict(connection.get("inference_profile") or {}),
                "adapter": dict(connection.get("adapter") or {}),
            }
        rows = wires_by_offering.setdefault(deployment["offering_id"], [])
        if wire_id not in rows:
            rows.append(wire_id)
    models: list[dict[str, Any]] = []
    for offering in bundle["offerings"]:
        if not offering.get("enabled", True):
            continue
        root_id = str(
            (offering.get("model") or {}).get("model_id")
            or offering.get("pending_model_id")
            or ""
        )
        if not root_id:
            continue
        entry: dict[str, Any] = {
            "model_id": root_id,
            "aliases": [],
            "capabilities": list(offering.get("capabilities") or []),
        }
        wire_ids = wires_by_offering.get(offering["offering_id"], [])
        if wire_ids:
            entry["request_ids"] = wire_ids
        else:
            request_contexts[root_id] = {
                "base_url": primary["base_url"],
                "protocol": primary.get("protocol") or "openai",
                "extra_headers": dict(primary.get("extra_headers") or {}),
                "inference_profile": dict(primary.get("inference_profile") or {}),
                "adapter": dict(primary.get("adapter") or {}),
            }
        models.append(entry)
    if not models:
        raise ModelRoutingError(
            (
                "Add a model and request name before detecting."
                if manual
                else "provider access has no enabled offerings to probe"
            ),
            kind="provider_probe_no_offerings",
        )
    return {
        "provider": {
            "id": str(bundle["provider"]["provider_id"]),
            "base_url": str(primary.get("base_url") or ""),
            "protocol": str(primary.get("protocol") or "openai") or "openai",
            "faces": {},
        },
        "models": models,
        "api_keys": api_keys,
        "oauth": eligible_oauth_names[0] if oauth_mode else "",
        "request_contexts": request_contexts,
        "credential_contexts": credential_contexts,
        "adapter": dict(primary.get("adapter") or {}),
        "extra_headers": dict(primary.get("extra_headers") or {}),
    }
