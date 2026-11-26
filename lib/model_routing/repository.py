"""Owner-aware repository and encrypted-secret boundary for model routing v2."""

from __future__ import annotations

import copy
from dataclasses import dataclass, field
import json
import secrets
import threading
import time
from collections.abc import Callable, Mapping
from typing import Any, Protocol

from lib.identity import require_user_id
from lib.secret_envelope import open_secret, seal_secret
from lib.utils import sha256_holding_gil

from .change_notifications import (
    mark_model_routing_secrets_changed,
    notify_model_routing_changed,
)
from .credential_envelope import credential_secret_display_hint

from .domain import (
    ModelRoutingError,
    empty_document,
    normalize_document,
    public_projection,
)


_SECRET_PURPOSE = "model-routing-credential"
_MAX_SECRET_BYTES = 8192

# Stable message prefix both SQL implementations use for a revision CAS miss.
# It identifies the retryable conflict without treating every
# ``database_conflict`` (a reused command id, for example) as replayable.
_CAS_CONFLICT_MESSAGE = "Model-routing revision changed from"


@dataclass(frozen=True, slots=True)
class OwnerBoundary:
    owner_user_id: int
    tenant_id: str = ""

    @classmethod
    def create(cls, owner_user_id: int, tenant_id: str | None = None) -> "OwnerBoundary":
        return cls(
            require_user_id(owner_user_id, context="model-routing owner"),
            str(tenant_id or "").strip(),
        )

    def payload(self) -> dict[str, Any]:
        return {
            "owner_user_id": self.owner_user_id,
            "tenant_id": self.tenant_id,
        }


@dataclass(frozen=True, slots=True)
class StoredAuthority:
    boundary: OwnerBoundary
    revision: int
    document: dict[str, Any]
    updated_at: float
    # True only when ``document`` is normalize_document's own fresh output,
    # so a request-scoped compiler indexes it without validating it again.
    normalized: bool = field(default=False, compare=False)

    def public_document(self) -> dict[str, Any]:
        return public_projection(self.document)


class RepositoryPort(Protocol):
    def get(self, boundary: OwnerBoundary) -> StoredAuthority: ...

    def compare_and_swap(
        self,
        boundary: OwnerBoundary,
        document: Mapping[str, Any],
        *,
        expected_revision: int,
        migration_receipt: Mapping[str, Any] | None = None,
        cancel_event=None,
        account_mutation=False,
        tier_mutation=False,
    ) -> StoredAuthority: ...

    def put_secret(
        self,
        boundary: OwnerBoundary,
        plaintext: str,
        *,
        secret_reference: str | None = None,
        subscription_account=False,
    ) -> dict[str, str]: ...

    def resolve_secret(self, boundary: OwnerBoundary, secret_reference: str, *, subscription_account=False) -> str: ...

    def delete_secret(self, boundary: OwnerBoundary, secret_reference: str) -> bool: ...

    def secret_metadata(self, boundary: OwnerBoundary) -> list[dict[str, Any]]: ...

    def migration_receipt(self, boundary: OwnerBoundary) -> dict[str, Any] | None: ...

    def record_migration_receipt(
        self, boundary: OwnerBoundary, receipt: Mapping[str, Any],
    ) -> dict[str, Any]: ...



def _canonical_digest(document: Any) -> bytes | None:
    try:
        canonical = json.dumps(document, ensure_ascii=False, sort_keys=True,
                               separators=(",", ":"), allow_nan=False)
    except (TypeError, ValueError, RecursionError):
        return None
    return sha256_holding_gil(canonical.encode("utf-8")).digest()


# Per owner boundary, the canonical digest of the last stored document that
# normalize_document returned unchanged (a pure function of the document under
# this process's pinned schema and defaults). It holds no document, revision or
# secret: every read still fetches and decodes its own owner revision, and only
# content byte-identical to a proven fixed point skips the walk. The value read
# is freshly decoded storage JSON, so it is already that walk's canonical output.
_CANONICAL_STORED_DIGESTS: dict[OwnerBoundary, bytes] = {}


def _normalized_stored_document(boundary: OwnerBoundary, stored: Any) -> dict[str, Any]:
    digest = _canonical_digest(stored)
    if digest is not None and _CANONICAL_STORED_DIGESTS.get(boundary) == digest:
        return stored
    document = normalize_document(stored)
    # ``==`` alone admits 1 == 1.0 and the digest alone a tuple for a list;
    # together they prove the decoded value is the canonical output itself.
    if digest is not None and document == stored and _canonical_digest(document) == digest:
        _CANONICAL_STORED_DIGESTS[boundary] = digest
    return document


def _validated_secret(plaintext: str) -> str:
    if not isinstance(plaintext, str):
        raise ModelRoutingError(
            "credential secret must be a string", kind="credential_secret_invalid")
    normalized = plaintext.strip()
    if len(normalized.encode("utf-8")) > _MAX_SECRET_BYTES:
        raise ModelRoutingError(
            f"credential secret exceeds {_MAX_SECRET_BYTES} bytes",
            kind="credential_secret_invalid",
        )
    return normalized


class ModelRoutingRepository:
    """Sidecar-backed revisioned aggregate repository.

    The aggregate commit and credential-secret write intentionally use
    separate semantic operations.  A failed CAS can leave only an encrypted,
    unreachable secret, which the bounded orphan-prune operation later
    reclaims; plaintext never enters the aggregate or its migration backup.
    """

    def _client(self, *, write: bool = False):
        from lib.storage.service import get_storage_client

        return get_storage_client(write=write)

    def get(self, boundary: OwnerBoundary) -> StoredAuthority:
        try:
            row = self._client().query("model_routing.get", boundary.payload())
        except Exception as exc:
            # Storage is an adapter detail of this repository.  Callers in
            # reusable routing/dispatch code must depend on the domain error
            # taxonomy, not on the concrete sidecar implementation.
            from lib.storage.errors import StorageError

            if not isinstance(exc, StorageError):
                raise
            raise ModelRoutingError(
                "model-routing authority is temporarily unavailable",
                kind="model_routing_storage_unavailable",
            ) from exc
        if row is None:
            return StoredAuthority(boundary, 0, empty_document(), 0.0)
        document = _normalized_stored_document(boundary, row["document"])
        revision = int(row["revision"])
        if document["revision"] != revision:
            raise ModelRoutingError(
                "stored aggregate revision does not match its repository row",
                kind="model_routing_storage_integrity",
            )
        return StoredAuthority(
            boundary=boundary,
            revision=revision,
            document=document,
            updated_at=float(row.get("updated_at") or 0.0),
            normalized=True,
        )

    def compare_and_swap(
        self,
        boundary: OwnerBoundary,
        document: Mapping[str, Any],
        *,
        expected_revision: int,
        migration_receipt: Mapping[str, Any] | None = None,
        cancel_event=None,
        account_mutation=False,
        tier_mutation=False,
    ) -> StoredAuthority:
        if isinstance(expected_revision, bool) or expected_revision < 0:
            raise ModelRoutingError("expected_revision must be non-negative")
        current = self.get(boundary)
        if current.revision != expected_revision:
            raise ModelRoutingError("model-routing aggregate changed concurrently", kind="model_routing_revision_conflict")
        from .registration import prepare_registration_document
        from .subscription_accounts import retain_private_accounts
        from lib.oauth.subscription_tiers import retain_private_tiers
        document = retain_private_accounts(document, current.document, account_mutation=account_mutation)
        document = retain_private_tiers(document, current.document, tier_mutation=tier_mutation)
        admitted = prepare_registration_document(document, previous=current.document)
        normalized = normalize_document(admitted, revision=expected_revision + 1)
        command_id = (
            f"model_routing.commit:{boundary.tenant_id}:"
            f"{boundary.owner_user_id}:{expected_revision}:{secrets.token_hex(8)}"
        )
        payload: dict[str, Any] = {
            **boundary.payload(),
            "expected_revision": expected_revision,
            "document": normalized,
            "updated_at": time.time(),
        }
        if migration_receipt is not None:
            payload["migration_receipt"] = copy.deepcopy(dict(migration_receipt))
        client = self._client(write=True)
        # Preparation can block. Already dispatched commands are not rolled back.
        if cancel_event is not None and cancel_event.is_set():
            raise TimeoutError('model routing publication cancelled before dispatch')
        try:
            row = client.command("model_routing.commit", payload, command_id)
        except Exception as exc:
            # Storage is an adapter detail of this repository. An optimistic
            # CAS conflict is the aggregate's normal concurrent-change signal:
            # expose it as the domain conflict so a conflict-aware caller can
            # re-read and replay. Older/native authorities still raise it.
            from lib.storage.errors import StorageError

            if (isinstance(exc, StorageError)
                    and exc.code == "database_conflict"
                    and str(exc.message).startswith(_CAS_CONFLICT_MESSAGE)):
                raise ModelRoutingError(
                    "model-routing aggregate changed concurrently",
                    kind="model_routing_revision_conflict",
                ) from exc
            raise
        if row is None:
            raise ModelRoutingError(
                "model-routing commit returned no authority",
                kind="model_routing_storage_integrity",
            )
        committed_revision = int(row.get("revision") or 0)
        expected_committed_revision = expected_revision + 1
        if committed_revision != expected_committed_revision:
            raise ModelRoutingError(
                "model-routing commit acknowledgement revision is invalid",
                kind="model_routing_storage_integrity",
            )
        # Every successful commit wakes open settings panels.  Best-effort:
        # the revisioned aggregate remains the only authority.
        notify_model_routing_changed(
            user_id=boundary.owner_user_id, rev=committed_revision)
        mark_model_routing_secrets_changed(
            user_id=boundary.owner_user_id, rev=committed_revision)
        return StoredAuthority(
            boundary=boundary,
            revision=committed_revision,
            # The mutation operation deliberately returns a receipt-small
            # acknowledgement.  ``normalized`` is the exact payload protected
            # by the command digest and revision CAS.
            document=copy.deepcopy(normalized),
            updated_at=float(row.get("updated_at") or 0.0),
        )

    def mutate(
        self,
        boundary: OwnerBoundary,
        mutation: Callable[[dict[str, Any]], Mapping[str, Any] | None],
    ) -> StoredAuthority:
        """Apply one aggregate mutation, re-reading and replaying every CAS race.

        A mutation that leaves the aggregate equal to the stored one returns
        the current authority WITHOUT a commit. The revision is the change
        stamp every other writer CASes against and every reader treats as
        "model routing changed" (settings reload, dispatch rebuild), so a
        write that only advances it makes concurrent owners lose their CAS for
        nothing. ``mutation`` may mutate ``working`` in place and return None;
        equality — not the return value — decides whether there is a change.

        A CAS conflict means another writer committed first. The retry is not
        a bounded allowance: the loop re-reads the new authority and replays
        the mutation against it until this writer commits its own change or
        the authority reports a non-conflict failure. ``mutation`` must be a
        pure function of the document it receives (and its captured inputs).
        """
        while True:
            authority = self.get(boundary)
            working = copy.deepcopy(authority.document)
            replacement = mutation(working)
            candidate = working if replacement is None else replacement
            if candidate == authority.document:
                return authority
            try:
                return self.compare_and_swap(
                    boundary, candidate, expected_revision=authority.revision)
            except ModelRoutingError as exc:
                if exc.kind == "model_routing_revision_conflict":
                    continue
                raise

    def put_secret(
        self,
        boundary: OwnerBoundary,
        plaintext: str,
        *,
        secret_reference: str | None = None,
        subscription_account=False,
    ) -> dict[str, str]:
        value = _validated_secret(plaintext)
        if secret_reference is not None and (subscription_account or secret_reference.strip().startswith('oauth_')):
            raise ModelRoutingError('Subscription account secret references are immutable')
        prefix = 'oauth' if subscription_account else 'mrs'
        reference = str(secret_reference or f"{prefix}_{secrets.token_hex(16)}").strip()
        if not reference or len(reference) > 256:
            raise ModelRoutingError(
                "secret_reference must be 1..256 characters",
                kind="credential_secret_invalid",
            )
        ciphertext = seal_secret(
            value,
            purpose=_SECRET_PURPOSE,
            owner_user_id=boundary.owner_user_id,
            record_id=reference,
        )
        row = self._client(write=True).command(
            "model_routing.secret.put",
            {
                **boundary.payload(),
                "secret_reference": reference,
                "ciphertext": ciphertext,
                "key_hint": '' if subscription_account else credential_secret_display_hint(value),
                "updated_at": time.time(),
            },
            f"model_routing.secret.put:{reference}:{secrets.token_hex(8)}",
        )
        # An in-place rewrite of a referenced secret changes a usable key
        # without any aggregate commit.
        mark_model_routing_secrets_changed(user_id=boundary.owner_user_id)
        return {
            "secret_reference": str(row["secret_reference"]),
            "key_hint": str(row.get("key_hint") or ""),
        }

    def resolve_secret(self, boundary: OwnerBoundary, secret_reference: str, *, subscription_account=False) -> str:
        reference = str(secret_reference or "").strip()
        if reference.startswith('oauth_') != subscription_account:
            raise ModelRoutingError('Credential secret not available', kind='credential_secret_missing')
        if not reference:
            return ""
        row = self._client().query(
            "model_routing.secret.get",
            {**boundary.payload(), "secret_reference": reference},
        )
        if row is None:
            raise ModelRoutingError(
                "credential secret reference does not exist",
                kind="credential_secret_missing",
            )
        return open_secret(
            str(row["ciphertext"]),
            purpose=_SECRET_PURPOSE,
            owner_user_id=boundary.owner_user_id,
            record_id=reference,
        )

    def secret_metadata(self, boundary: OwnerBoundary) -> list[dict[str, Any]]:
        rows = self._client().query(
            "model_routing.secret.list", boundary.payload())
        return [dict(row) for row in rows if not row['secret_reference'].startswith('oauth_')]

    def delete_secret(self, boundary: OwnerBoundary, secret_reference: str) -> bool:
        row = self._client(write=True).command(
            "model_routing.secret.delete",
            {**boundary.payload(), "secret_reference": secret_reference},
            f"model_routing.secret.delete:{secret_reference}:{secrets.token_hex(8)}",
        )
        mark_model_routing_secrets_changed(user_id=boundary.owner_user_id)
        return bool(row and row.get("deleted"))

    def prune_orphan_secrets(
        self,
        boundary: OwnerBoundary,
        *,
        older_than_seconds: float = 24 * 60 * 60,
    ) -> dict[str, Any]:
        authority = self.get(boundary)
        active = sorted({
            str(row.get("secret_reference") or "")
            for row in authority.document["credentials"]
            if row.get("secret_reference")
        })
        return dict(self._client(write=True).command(
            "model_routing.secret.prune",
            {
                **boundary.payload(),
                "active_secret_references": active,
                "updated_before": time.time() - max(0.0, older_than_seconds),
            },
            None,
        ))

    def migration_receipt(self, boundary: OwnerBoundary) -> dict[str, Any] | None:
        row = self._client().query(
            "model_routing.migration_receipt", boundary.payload())
        return None if row is None else dict(row)

    def record_migration_receipt(
        self, boundary: OwnerBoundary, receipt: Mapping[str, Any],
    ) -> dict[str, Any]:
        row = self._client(write=True).command(
            "model_routing.migration_receipt.put",
            {
                **boundary.payload(),
                "migration_receipt": copy.deepcopy(dict(receipt)),
                "document": empty_document(),
                "updated_at": time.time(),
            },
            f"model_routing.migration_receipt.put:{boundary.tenant_id}:"
            f"{boundary.owner_user_id}:{secrets.token_hex(8)}",
        )
        return dict(row)


class InMemoryModelRoutingRepository:
    """Bounded transient repository for tests and the storage-free agent."""

    def __init__(self) -> None:
        self._lock = threading.RLock()
        self._authorities: dict[OwnerBoundary, StoredAuthority] = {}
        self._secrets: dict[tuple[OwnerBoundary, str], str] = {}
        self._receipts: dict[OwnerBoundary, dict[str, Any]] = {}

    def get(self, boundary: OwnerBoundary) -> StoredAuthority:
        with self._lock:
            row = self._authorities.get(boundary)
            if row is None:
                return StoredAuthority(boundary, 0, empty_document(), 0.0)
            return StoredAuthority(
                boundary, row.revision, copy.deepcopy(row.document), row.updated_at)

    def compare_and_swap(
        self,
        boundary: OwnerBoundary,
        document: Mapping[str, Any],
        *,
        expected_revision: int,
        migration_receipt: Mapping[str, Any] | None = None,
        cancel_event=None,
        account_mutation=False,
        tier_mutation=False,
    ) -> StoredAuthority:
        with self._lock:
            current = self._authorities.get(boundary)
            current_revision = 0 if current is None else current.revision
            if current_revision != expected_revision:
                raise ModelRoutingError(
                    "model-routing aggregate changed concurrently",
                    kind="model_routing_revision_conflict",
                )
            from .registration import prepare_registration_document
            from .subscription_accounts import retain_private_accounts
            from lib.oauth.subscription_tiers import retain_private_tiers
            previous = current.document if current else empty_document()
            document = retain_private_accounts(document, previous, account_mutation=account_mutation)
            document = retain_private_tiers(document, previous, tier_mutation=tier_mutation)
            admitted = prepare_registration_document(document, previous=previous)
            normalized = normalize_document(admitted, revision=expected_revision + 1)
            row = StoredAuthority(
                boundary, expected_revision + 1, copy.deepcopy(normalized), time.time())
            if cancel_event is not None and cancel_event.is_set():
                raise TimeoutError('model routing publication cancelled before dispatch')
            self._authorities[boundary] = row
            if migration_receipt is not None:
                self._receipts[boundary] = {
                    "revision": row.revision,
                    "backup": None if current is None else copy.deepcopy(current.document),
                    "receipt": copy.deepcopy(dict(migration_receipt)),
                    "updated_at": row.updated_at,
                }
        # Same wake-hint contract as the durable implementation.
        notify_model_routing_changed(
            user_id=boundary.owner_user_id, rev=row.revision)
        return self.get(boundary)

    def mutate(
        self,
        boundary: OwnerBoundary,
        mutation: Callable[[dict[str, Any]], Mapping[str, Any] | None],
    ) -> StoredAuthority:
        """In-memory mirror of ``ModelRoutingRepository.mutate``."""
        while True:
            authority = self.get(boundary)
            working = copy.deepcopy(authority.document)
            replacement = mutation(working)
            candidate = working if replacement is None else replacement
            if candidate == authority.document:
                return authority
            try:
                return self.compare_and_swap(
                    boundary, candidate, expected_revision=authority.revision)
            except ModelRoutingError as exc:
                if exc.kind == "model_routing_revision_conflict":
                    continue
                raise

    def put_secret(
        self,
        boundary: OwnerBoundary,
        plaintext: str,
        *,
        secret_reference: str | None = None,
        subscription_account=False,
    ) -> dict[str, str]:
        value = _validated_secret(plaintext)
        if secret_reference is not None and (subscription_account or secret_reference.strip().startswith('oauth_')):
            raise ModelRoutingError('Subscription account secret references are immutable')
        prefix = 'oauth' if subscription_account else 'mrs'
        reference = secret_reference or f"{prefix}_{secrets.token_hex(16)}"
        with self._lock:
            self._secrets[(boundary, reference)] = value
        return {
            "secret_reference": reference,
            "key_hint": '' if subscription_account else credential_secret_display_hint(value),
        }

    def resolve_secret(self, boundary: OwnerBoundary, secret_reference: str, *, subscription_account=False) -> str:
        if secret_reference.startswith('oauth_') != subscription_account:
            raise ModelRoutingError('Credential secret not available', kind='credential_secret_missing')
        try:
            return self._secrets[(boundary, secret_reference)]
        except KeyError as exc:
            raise ModelRoutingError(
                "credential secret reference does not exist",
                kind="credential_secret_missing",
            ) from exc

    def secret_metadata(self, boundary: OwnerBoundary) -> list[dict[str, Any]]:
        with self._lock:
            return [
                {
                    "secret_reference": reference,
                    "key_hint": credential_secret_display_hint(value),
                }
                for (owner, reference), value in self._secrets.items()
                if owner == boundary and not reference.startswith('oauth_')
            ]

    def delete_secret(self, boundary: OwnerBoundary, secret_reference: str) -> bool:
        with self._lock:
            authority = self._authorities.get(boundary)
            if authority is not None and any(
                row.get("secret_reference") == secret_reference
                for row in authority.document["credentials"] + authority.document.get('subscription_accounts', [])
            ):
                return False
            return self._secrets.pop((boundary, secret_reference), None) is not None

    def migration_receipt(self, boundary: OwnerBoundary) -> dict[str, Any] | None:
        with self._lock:
            row = self._receipts.get(boundary)
            return None if row is None else copy.deepcopy(row)

    def record_migration_receipt(
        self, boundary: OwnerBoundary, receipt: Mapping[str, Any],
    ) -> dict[str, Any]:
        with self._lock:
            authority = self._authorities.get(boundary)
            row = {
                "revision": 0 if authority is None else authority.revision,
                "backup": None,
                "receipt": copy.deepcopy(dict(receipt)),
                "updated_at": time.time(),
            }
            self._receipts[boundary] = row
            return copy.deepcopy(row)


__all__ = [
    "InMemoryModelRoutingRepository",
    "ModelRoutingRepository",
    "OwnerBoundary",
    "RepositoryPort",
    "StoredAuthority",
]
