"""One-way legacy provider/catalog import into `tofu.model-routing/v2`.

Planning and validation delegate to pure Rust via ``_rust_bridge``; secret
writes and atomic repository CAS remain in ``execute_migration``.
"""

from __future__ import annotations

from collections.abc import Callable, Mapping, Sequence
import copy
from dataclasses import dataclass, field
import hashlib
import time
from typing import Any

from lib.log import get_logger
from lib.model_routing._rust_bridge import call as _rust_call

from .display_names import price_names_digest
from .domain import CONTRACT_VERSION, _extra_thinking_formats
from .model_defaults import current_model_defaults
from .repository import OwnerBoundary, RepositoryPort, StoredAuthority

_DEFAULT_CONTEXT_WINDOW = 128_000
logger = get_logger(__name__)


def _stable_id(prefix: str, *parts: object) -> str:
    digest = hashlib.sha256(
        "\0".join(str(part or "") for part in parts).encode("utf-8")
    ).hexdigest()[:24]
    return f"{prefix}_{digest}"


def _protocol(value: object, base_url: str = "") -> str:
    return str(
        _rust_call(
            "normalize_protocol",
            {"value": value, "base_url": str(base_url or "")},
        )
    )


def _pricing(value: object) -> dict[str, Any] | None:
    return _rust_call("parse_pricing", {"value": value})


def _quality_rank(row: Mapping[str, Any]) -> float:
    return float(_rust_call("quality_rank", {"row": dict(row)}))


def creator_row(creator_id: str) -> dict[str, str]:
    return dict(_rust_call("creator_row", {"creator_id": str(creator_id)}))


def model_lifecycle(model_id: str) -> str:
    return str(_rust_call("model_lifecycle", {"model_id": str(model_id)}))


@dataclass(frozen=True, slots=True)
class MigrationIssue:
    severity: str
    code: str
    message: str
    path: str = ""
    candidates: tuple[dict[str, str], ...] = ()

    def public_dict(self) -> dict[str, Any]:
        result: dict[str, Any] = {
            "severity": self.severity,
            "code": self.code,
            "message": self.message,
        }
        if self.path:
            result["path"] = self.path
        if self.candidates:
            result["candidates"] = [dict(candidate) for candidate in self.candidates]
        return result


@dataclass(frozen=True, slots=True, repr=False)
class PendingSecret:
    credential_id: str
    secret_reference: str
    plaintext: str
    key_hint: str

    def __repr__(self) -> str:
        return (
            "PendingSecret(credential_id=%r, secret_reference=%r, "
            "plaintext=<redacted>, key_hint=%r)"
            % (self.credential_id, self.secret_reference, self.key_hint)
        )


@dataclass(slots=True)
class MigrationPlan:
    document: dict[str, Any]
    issues: list[MigrationIssue]
    source_digest: str
    redacted_backup: dict[str, Any]
    _secrets: list[PendingSecret] = field(default_factory=list, repr=False)

    @property
    def blocking_issues(self) -> list[MigrationIssue]:
        return [issue for issue in self.issues if issue.severity == "error"]

    def public_dict(self) -> dict[str, Any]:
        return {
            "contract_version": CONTRACT_VERSION,
            "source_digest": self.source_digest,
            "entity_counts": {
                key: len(self.document[key])
                for key in (
                    "creators",
                    "models",
                    "providers",
                    "provider_accesses",
                    "connections",
                    "credentials",
                    "offerings",
                    "deployments",
                )
            },
            "secrets": [
                {
                    "credential_id": secret.credential_id,
                    "secret_reference": secret.secret_reference,
                    "key_hint": secret.key_hint,
                }
                for secret in self._secrets
            ],
            "issues": [issue.public_dict() for issue in self.issues],
            "ready": not self.blocking_issues,
        }


@dataclass(frozen=True, slots=True)
class MigrationResult:
    enabled: bool
    authority: StoredAuthority | None
    receipt: dict[str, Any]


def plan_legacy_migration(
    server_config: Mapping[str, Any] | None,
    *,
    byo_providers: Sequence[Mapping[str, Any]] = (),
    official_directory: Sequence[Mapping[str, Any]] | None = None,
) -> MigrationPlan:
    """Build a deterministic, secret-redacted migration plan from legacy config."""
    defaults = current_model_defaults()
    res = _rust_call(
        "plan_legacy_migration",
        {
            "server_config": dict(server_config) if isinstance(server_config, Mapping) else {},
            "byo_providers": list(byo_providers or ()),
            "official_directory": list(official_directory or ()),
            "price_names_digest": price_names_digest(),
            **defaults.defaults_payload(),
            "extra_thinking_formats": _extra_thinking_formats(),
        },
    )
    issues = [
        MigrationIssue(
            severity=str(item["severity"]),
            code=str(item["code"]),
            message=str(item["message"]),
            path=str(item.get("path") or ""),
            candidates=tuple(dict(c) for c in (item.get("candidates") or ())),
        )
        for item in res["issues"]
    ]
    secrets = [
        PendingSecret(
            credential_id=str(s["credential_id"]),
            secret_reference=str(s["secret_reference"]),
            plaintext=str(s["plaintext"]),
            key_hint=str(s["key_hint"]),
        )
        for s in res["secrets"]
    ]
    return MigrationPlan(
        document=res["document"],
        issues=issues,
        source_digest=str(res["source_digest"]),
        redacted_backup=res["redacted_backup"],
        _secrets=secrets,
    )


def validate_migration_plan(
    plan: MigrationPlan,
    *,
    existing_secret_references: Sequence[str] = (),
) -> dict[str, Any]:
    """Verify entity counts, secret references, and candidate compilation."""
    defaults = current_model_defaults()
    return dict(
        _rust_call(
            "validate_migration_plan",
            {
                "document": plan.document,
                "has_blocking_issues": bool(plan.blocking_issues),
                "planned_secret_references": [s.secret_reference for s in plan._secrets],
                "existing_secret_references": [str(r) for r in existing_secret_references],
                **defaults.defaults_payload(),
                "extra_thinking_formats": _extra_thinking_formats(),
                "now": float(time.time()),
            },
        )
    )


def execute_migration(
    repository: RepositoryPort,
    boundary: OwnerBoundary,
    plan: MigrationPlan,
    *,
    now: Callable[[], float] = time.time,
) -> MigrationResult:
    """Write secrets, validate staging, then atomically switch authority."""
    receipt_id = _stable_id(
        "migration", boundary.tenant_id, boundary.owner_user_id, plan.source_digest
    )
    base_receipt: dict[str, Any] = {
        "receipt_id": receipt_id,
        "source_digest": plan.source_digest,
        "started_at": now(),
        "redacted_backup": copy.deepcopy(plan.redacted_backup),
        "status": "pending",
    }

    def persist_failure_receipt(receipt: Mapping[str, Any]) -> None:
        try:
            repository.record_migration_receipt(boundary, receipt)
        except Exception as receipt_error:
            logger.warning(
                "Model-routing migration receipt persistence failed owner=%s: %s",
                boundary.owner_user_id,
                str(receipt_error)[:300],
            )

    if plan.blocking_issues:
        receipt = {
            **base_receipt,
            "status": "rejected",
            "issues": [issue.public_dict() for issue in plan.blocking_issues],
            "finished_at": now(),
        }
        persist_failure_receipt(receipt)
        return MigrationResult(False, None, receipt)

    try:
        existing_metadata = getattr(
            repository, "secret_metadata", lambda _boundary: []
        )(boundary)
        existing_refs = [row["secret_reference"] for row in existing_metadata]
        written_refs: list[str] = []
        for pending in plan._secrets:
            repository.put_secret(
                boundary,
                pending.plaintext,
                secret_reference=pending.secret_reference,
            )
            written_refs.append(pending.secret_reference)
        validation = validate_migration_plan(
            plan, existing_secret_references=[*existing_refs, *written_refs]
        )
        current = repository.get(boundary)
        staged = copy.deepcopy(plan.document)
        staged["migration"] = {
            "source": "legacy_provider_configuration",
            "migrated_at": now(),
            "receipt_id": receipt_id,
        }
        receipt = {
            **base_receipt,
            "status": "committed",
            "validation": validation,
            "from_revision": current.revision,
            "to_revision": current.revision + 1,
            "finished_at": now(),
        }
        authority = repository.compare_and_swap(
            boundary,
            staged,
            expected_revision=current.revision,
            migration_receipt=receipt,
        )
        return MigrationResult(True, authority, receipt)
    except Exception as exc:
        logger.warning(
            "Model-routing migration failed owner=%s tenant=%s error=%s: %s",
            boundary.owner_user_id,
            boundary.tenant_id,
            type(exc).__name__,
            str(exc)[:300],
        )
        receipt = {
            **base_receipt,
            "status": "failed",
            "error_kind": str(getattr(exc, "kind", "model_routing_migration_failed")),
            "error": str(exc)[:500],
            "finished_at": now(),
        }
        persist_failure_receipt(receipt)
        return MigrationResult(False, None, receipt)


__all__ = [
    "MigrationIssue",
    "MigrationPlan",
    "MigrationResult",
    "execute_migration",
    "plan_legacy_migration",
    "validate_migration_plan",
]
