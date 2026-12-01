"""CAS mutations for one owner-scoped, system-managed ProviderAccess bundle.

Pure aggregate transformations (URL projection, resource removal, user-config
preservation, unreferenced secret computation) delegate to Rust via
``_rust_bridge``; repository CAS & secret I/O stay here.
"""

from __future__ import annotations

import copy
from dataclasses import dataclass
from typing import Any, Iterable, Mapping

from lib.log import get_logger
from lib.model_routing._rust_bridge import call as _rust_call
from lib.model_routing._rust_bridge import sync_document_in_place as _sync_doc

from .domain import ModelRoutingError, normalize_document
from .repository import OwnerBoundary, RepositoryPort, StoredAuthority

logger = get_logger(__name__)

_MAX_COMMIT_ATTEMPTS = 4
_BUNDLE_COLLECTIONS = (
    "providers",
    "provider_accesses",
    "connections",
    "credentials",
    "offerings",
    "deployments",
)


@dataclass(frozen=True, slots=True)
class ManagedProviderMutation:
    """Result of one idempotent managed-provider aggregate mutation."""

    authority: StoredAuthority
    provider_id: str
    changed: bool


def connection_urls(document: Mapping[str, Any]) -> dict[str, list[str]]:
    """Project configured v2 Connection URLs by Provider."""
    return dict(_rust_call("connection_urls", {"document": dict(document)}))


def remove_provider_resources(
    document: Mapping[str, Any], provider_id: str
) -> tuple[dict[str, Any], list[str]]:
    """Return a detached candidate and sorted, unique cleanup references."""
    res = _rust_call(
        "remove_provider_resources",
        {"document": dict(document), "provider_id": str(provider_id)},
    )
    return dict(res["document"]), list(res["removed_secret_references"])


def remove_provider_resources_in_place(
    document: dict[str, Any], provider_id: str
) -> list[str]:
    """Remove a Provider's owned rows from a caller-owned candidate."""
    res = _rust_call(
        "remove_provider_resources_in_place",
        {"document": document, "provider_id": str(provider_id)},
    )
    _sync_doc(document, res["document"])
    return list(res["removed_secret_references"])


def _preserve_user_configuration(
    document: Mapping[str, Any],
    provider_id: str,
    bundle: dict[str, list[dict[str, Any]]],
) -> dict[str, list[dict[str, Any]]]:
    """Carry Settings-owned policy across a refresh of discovered facts."""
    return dict(
        _rust_call(
            "preserve_user_configuration",
            {
                "document": dict(document),
                "provider_id": str(provider_id),
                "bundle": bundle,
            },
        )
    )


def unreferenced_secret_references(
    document: Mapping[str, Any], references: Iterable[str]
) -> list[str]:
    """Select cleanup candidates absent from an owner's committed aggregate."""
    _ = document["credentials"]
    return list(
        _rust_call(
            "unreferenced_secret_references",
            {
                "document": dict(document),
                "references": [str(r) for r in references],
            },
        )
    )


def _delete_unreferenced_secrets(
    repository: RepositoryPort,
    boundary: OwnerBoundary,
    references: set[str],
    authority: StoredAuthority | None,
) -> None:
    for reference in unreferenced_secret_references(
        authority.document if authority else {"credentials": []},
        sorted(references),
    ):
        try:
            repository.delete_secret(boundary, reference)
        except Exception as exc:
            logger.debug(
                "Managed provider secret cleanup deferred for %s: %s",
                reference,
                exc,
            )


def replace_managed_provider(
    repository: RepositoryPort,
    boundary: OwnerBoundary,
    *,
    provider_id: str,
    bundle: Mapping[str, list[Mapping[str, Any]]],
    credential_plaintexts: Mapping[str, str] | None = None,
    require_unclaimed_connection: bool = False,
) -> ManagedProviderMutation:
    """Replace one managed bundle with bounded CAS and secret-safe retries."""
    source_bundle = {
        collection: [copy.deepcopy(dict(row)) for row in bundle.get(collection, [])]
        for collection in _BUNDLE_COLLECTIONS
    }
    plaintexts = dict(credential_plaintexts or {})
    created_secret_metadata: dict[str, dict[str, str]] = {}
    created_references: set[str] = set()
    stale_references: set[str] = set()
    last_authority: StoredAuthority | None = None

    try:
        for _attempt in range(_MAX_COMMIT_ATTEMPTS):
            authority = repository.get(boundary)
            last_authority = authority
            if authority.revision <= 0:
                raise ModelRoutingError(
                    "model-routing v2 authority is not active for this owner",
                    kind="model_routing_authority_inactive",
                )
            if require_unclaimed_connection:
                wanted_urls = {
                    str(row.get("base_url") or "").rstrip("/")
                    for row in source_bundle["connections"]
                }
                for existing_provider_id, urls in connection_urls(
                    authority.document
                ).items():
                    if existing_provider_id != provider_id and (
                        wanted_urls & {url.rstrip("/") for url in urls}
                    ):
                        return ManagedProviderMutation(authority, provider_id, False)

            refreshed = _preserve_user_configuration(
                authority.document, provider_id, source_bundle
            )
            old_credentials = {
                row.get("credential_id"): row
                for row in authority.document["credentials"]
            }
            for credential in refreshed["credentials"]:
                credential_id = str(credential.get("credential_id") or "")
                if credential_id not in plaintexts:
                    continue
                plaintext = plaintexts[credential_id]
                metadata = created_secret_metadata.get(credential_id)
                old_credential = old_credentials.get(credential_id)
                old_reference = str(
                    (old_credential or {}).get("secret_reference") or ""
                )
                if metadata is None and old_reference:
                    try:
                        if (
                            repository.resolve_secret(boundary, old_reference)
                            == plaintext
                        ):
                            metadata = {
                                "secret_reference": old_reference,
                                "key_hint": str(
                                    (old_credential or {}).get("key_hint") or ""
                                ),
                            }
                    except ModelRoutingError:
                        metadata = None
                if metadata is None:
                    metadata = repository.put_secret(boundary, plaintext)
                    created_secret_metadata[credential_id] = metadata
                    created_references.add(metadata["secret_reference"])
                credential.update(metadata)

            candidate, removed_references = remove_provider_resources(
                authority.document, provider_id
            )
            stale_references.update(removed_references)
            for collection, rows in refreshed.items():
                candidate[collection].extend(copy.deepcopy(rows))
            from .catalog_identity import reconcile_catalog_identities

            access_id = refreshed["provider_accesses"][0]["provider_access_id"]
            reconcile_catalog_identities(candidate, access_id=access_id)
            candidate = normalize_document(candidate, revision=authority.revision)
            if candidate == authority.document:
                _delete_unreferenced_secrets(
                    repository, boundary, created_references, authority
                )
                return ManagedProviderMutation(authority, provider_id, False)
            try:
                committed = repository.compare_and_swap(
                    boundary,
                    candidate,
                    expected_revision=authority.revision,
                )
            except ModelRoutingError as exc:
                if exc.kind == "model_routing_revision_conflict":
                    continue
                raise
            _delete_unreferenced_secrets(
                repository,
                boundary,
                stale_references | created_references,
                committed,
            )
            return ManagedProviderMutation(committed, provider_id, True)
        raise ModelRoutingError(
            "model-routing aggregate kept changing during provider update",
            kind="model_routing_revision_conflict",
        )
    except Exception:
        _delete_unreferenced_secrets(
            repository, boundary, created_references, last_authority
        )
        raise


def delete_managed_provider(
    repository: RepositoryPort,
    boundary: OwnerBoundary,
    *,
    provider_id: str,
) -> ManagedProviderMutation:
    """Delete one provider and only its owner-scoped resources."""
    for _attempt in range(_MAX_COMMIT_ATTEMPTS):
        authority = repository.get(boundary)
        if authority.revision <= 0:
            raise ModelRoutingError(
                "model-routing v2 authority is not active for this owner",
                kind="model_routing_authority_inactive",
            )
        candidate, secret_references = remove_provider_resources(
            authority.document, provider_id
        )
        candidate = normalize_document(candidate, revision=authority.revision)
        if candidate == authority.document:
            return ManagedProviderMutation(authority, provider_id, False)
        try:
            committed = repository.compare_and_swap(
                boundary,
                candidate,
                expected_revision=authority.revision,
            )
        except ModelRoutingError as exc:
            if exc.kind == "model_routing_revision_conflict":
                continue
            raise
        _delete_unreferenced_secrets(
            repository, boundary, set(secret_references), committed
        )
        return ManagedProviderMutation(committed, provider_id, True)
    raise ModelRoutingError(
        "model-routing aggregate kept changing during provider removal",
        kind="model_routing_revision_conflict",
    )


__all__ = [
    "ManagedProviderMutation",
    "connection_urls",
    "delete_managed_provider",
    "remove_provider_resources",
    "remove_provider_resources_in_place",
    "replace_managed_provider",
    "unreferenced_secret_references",
]
