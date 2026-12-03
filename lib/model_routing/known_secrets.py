"""Owner-scoped read of an owner's model-routing credential secrets."""

from __future__ import annotations

from collections.abc import Iterator

from .credential_envelope import decode_credential_envelope
from .domain import ModelRoutingError
from .repository import ModelRoutingRepository, OwnerBoundary, RepositoryPort


def owner_credential_keys(boundary: OwnerBoundary, *, repository: RepositoryPort | None = None) -> Iterator[tuple[str, str]]:
    """Yield ``(credential_id, key)`` for the owner's stored credentials."""
    repo = repository or ModelRoutingRepository()
    for credential in repo.get(boundary).document.get("credentials") or ():
        reference = str(credential.get("secret_reference") or "")
        if not reference:
            continue
        try:
            plaintext = repo.resolve_secret(boundary, reference)
        except ModelRoutingError as exc:
            if exc.kind == "credential_secret_missing":
                continue
            raise
        envelope = decode_credential_envelope(plaintext)
        key = str(envelope.get("api_key") or "") if envelope is not None else (plaintext if credential.get("kind") == "api_key" else "")
        if key:
            yield str(credential.get("credential_id") or "?"), key


__all__ = ["owner_credential_keys"]
