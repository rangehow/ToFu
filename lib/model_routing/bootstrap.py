"""One-way startup cutover from legacy configuration to the v2 authority.

Pending-provider parsing/planning, incomplete-cutover filtering/merging, and
credential-secret header relocation delegate to pure Rust via ``_rust_bridge``;
filesystem, environment, legacy config reads, and repository CAS stay here.
"""

from __future__ import annotations

import copy
import os

from lib.config_dir import config_path
from lib.identity import PERSONAL_USER_ID
from lib.log import get_logger
from lib.model_routing._rust_bridge import call as _rust_call

from .domain import ModelRoutingError, _extra_thinking_formats, empty_document
from .managed_provider import replace_managed_provider
from .migration import MigrationPlan, execute_migration, plan_legacy_migration
from .repository import ModelRoutingRepository, OwnerBoundary

logger = get_logger(__name__)
_PENDING_PROVIDER_CONTRACT = "tofu.bootstrap-provider-stage/v1"
_MAX_PENDING_PROVIDER_BYTES = 4 * 1024 * 1024


def _pending_provider_path() -> str:
    return config_path(".bootstrap-provider-pending.json")


def _read_pending_provider() -> dict | None:
    try:
        with open(_pending_provider_path(), "rb") as pending_file:
            encoded = pending_file.read(_MAX_PENDING_PROVIDER_BYTES + 1)
    except FileNotFoundError:
        return None
    if len(encoded) > _MAX_PENDING_PROVIDER_BYTES:
        raise ModelRoutingError("bootstrap provider draft exceeds 4 MiB", kind="bootstrap_provider_invalid")
    try:
        raw_text = encoded.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise ModelRoutingError("bootstrap provider draft is not valid JSON", kind="bootstrap_provider_invalid") from exc
    return dict(_rust_call("bootstrap_parse_pending_provider", {"raw_text": raw_text}))


def _import_pending_provider(repository: ModelRoutingRepository, boundary: OwnerBoundary) -> dict | None:
    """Import and consume the repair launcher's secret-free v2 draft."""
    pending = _read_pending_provider()
    if pending is None:
        return None
    from lib.model_info.catalog_supply import eligible_catalog_rows

    staged_models = pending.get("models") or []
    filtered = list(eligible_catalog_rows(staged_models)) if isinstance(staged_models, list) else []
    planned = _rust_call("bootstrap_plan_pending_provider", {
        "pending": pending,
        "filtered_models": filtered,
        "raw_secret": os.environ.get(str(pending.get("credential_env") or ""), ""),
    })
    mutation = replace_managed_provider(
        repository,
        boundary,
        provider_id=planned["provider_id"],
        bundle=planned["fragment"],
        credential_plaintexts={planned["credential_id"]: planned["api_key"]},
    )
    try:
        os.unlink(_pending_provider_path())
    except OSError as exc:
        logger.warning("Could not remove imported bootstrap provider draft: %s", exc)
    logger.info(
        "Imported bootstrap provider into model-routing v2 owner=%s provider=%s revision=%s",
        boundary.owner_user_id, planned["provider_id"], mutation.authority.revision,
    )
    return {
        "status": "imported",
        "provider_id": planned["provider_id"],
        "revision": mutation.authority.revision,
        "changed": mutation.changed,
    }


def _legacy_sources(boundary: OwnerBoundary) -> tuple[dict, list[dict]]:
    from lib import _load_server_config
    from lib.byo.byo_providers import get_provider, list_providers

    rows = list_providers(boundary.owner_user_id, tenant_id=boundary.tenant_id)
    private_rows = [
        provider
        for row in rows
        if (provider := get_provider(row["id"], boundary.owner_user_id, tenant_id=boundary.tenant_id)) is not None
    ]
    return _load_server_config(), private_rows


def _merge_missing_legacy_plan(current_document: dict, plan: MigrationPlan) -> MigrationPlan:
    """Compose a failed-cutover repair without replacing v2-only providers."""
    from .model_defaults import current_model_defaults

    merged_doc = _rust_call("bootstrap_merge_missing_legacy_plan", {
        "current_document": current_document,
        "plan_document": plan.document,
        **current_model_defaults().defaults_payload(),
        "extra_thinking_formats": _extra_thinking_formats(),
    })
    return MigrationPlan(
        document=merged_doc,
        issues=list(plan.issues),
        source_digest=plan.source_digest,
        redacted_backup=copy.deepcopy(plan.redacted_backup),
        _secrets=list(plan._secrets),
    )


def _recover_missing_legacy_providers(repository: ModelRoutingRepository, boundary: OwnerBoundary, current) -> dict | None:
    """Retry an incomplete first cutover while preserving later v2 writes."""
    if current.document.get("migration"):
        return None
    server_config, private_rows = _legacy_sources(boundary)
    filtered = _rust_call("bootstrap_filter_missing_legacy", {
        "current_document": current.document,
        "server_config": server_config,
        "private_rows": private_rows,
    })
    if filtered is None:
        return None
    plan = plan_legacy_migration(
        filtered["repair_config"],
        byo_providers=filtered["missing_private"],
        official_directory=current.document["models"],
    )
    migration = execute_migration(repository, boundary, _merge_missing_legacy_plan(current.document, plan))
    if not migration.enabled or migration.authority is None:
        logger.error("Model-routing legacy recovery not activated owner=%s receipt=%s", boundary.owner_user_id, migration.receipt.get("receipt_id", ""))
        return {"status": "migration_failed", "owner_user_id": boundary.owner_user_id, "revision": current.revision, "receipt": migration.receipt}
    logger.info("Recovered %d legacy ProviderAccess resources into v2 owner=%s revision=%s", filtered["missing_count"], boundary.owner_user_id, migration.authority.revision)
    return {"status": "recovered_legacy", "owner_user_id": boundary.owner_user_id, "revision": migration.authority.revision, "receipt": migration.receipt}


def _repair_credential_secrets(repository: ModelRoutingRepository, boundary: OwnerBoundary) -> int:
    """Relocate inspectable headers out of credential envelopes and fix hints."""
    authority = repository.get(boundary)
    resolved: dict[str, str] = {}
    for credential in authority.document["credentials"]:
        reference = str(credential.get("secret_reference") or "")
        if not reference or reference in resolved:
            continue
        try:
            resolved[reference] = repository.resolve_secret(boundary, reference)
        except Exception as exc:
            logger.debug("credential secret resolution failed: %s", type(exc).__name__)
    plan = _rust_call("bootstrap_plan_credential_secret_repair", {"document": authority.document, "resolved_secrets": resolved})
    header_delta, hint_updates = plan["header_delta"], plan["hint_updates"]
    if not hint_updates and not header_delta:
        return 0

    def apply(document: dict) -> None:
        for connection in document["connections"]:
            delta = header_delta.get(str(connection.get("connection_id") or ""))
            if delta is not None:
                connection["extra_headers"] = dict(delta)
        for credential in document["credentials"]:
            hint = hint_updates.get(str(credential.get("credential_id") or ""))
            if hint is not None:
                credential["key_hint"] = hint

    repository.mutate(boundary, apply)
    for reference, secret_plaintext in plan["reseal"]:
        repository.put_secret(boundary, secret_plaintext, secret_reference=reference)
    moved_headers = int(plan["moved_headers"])
    logger.info(
        "Repaired credential secrets owner=%s revision=%s (headers relocated=%d, hints=%d)",
        boundary.owner_user_id, repository.get(boundary).revision, moved_headers, len(hint_updates),
    )
    return moved_headers + len(hint_updates)


def bootstrap_owner_model_routing(boundary: OwnerBoundary, *, repository: ModelRoutingRepository | None = None) -> dict:
    """Activate v2 once, then reconcile any staged first-run provider."""
    authority_repository = repository or ModelRoutingRepository()
    current = authority_repository.get(boundary)
    from .carried_import import import_carried_model_routing

    if current.revision:
        try:
            _repair_credential_secrets(authority_repository, boundary)
            current = authority_repository.get(boundary)
        except Exception as exc:
            logger.warning("Credential secret repair deferred owner=%s: %s", boundary.owner_user_id, str(exc)[:300])
        result = _recover_missing_legacy_providers(authority_repository, boundary, current) or {
            "status": "already_active", "revision": current.revision, "owner_user_id": boundary.owner_user_id,
        }
        carried = import_carried_model_routing(authority_repository, boundary)
        if carried is not None and carried["status"] != "skipped_active_authority":
            result = carried
    else:
        carried = import_carried_model_routing(authority_repository, boundary)
        if carried is not None:
            return carried
        server_config, private_rows = _legacy_sources(boundary)
        legacy_providers = server_config.get("providers")
        if not ((isinstance(legacy_providers, list) and bool(legacy_providers)) or bool(private_rows)):
            activated = authority_repository.compare_and_swap(boundary, empty_document(), expected_revision=0)
            result = {"status": "initialized_empty", "revision": activated.revision, "owner_user_id": boundary.owner_user_id}
        else:
            migration = execute_migration(authority_repository, boundary, plan_legacy_migration(server_config, byo_providers=private_rows))
            if not migration.enabled or migration.authority is None:
                logger.error("Model-routing v2 migration not activated owner=%s receipt=%s", boundary.owner_user_id, migration.receipt.get("receipt_id", ""))
                return {"status": "migration_failed", "owner_user_id": boundary.owner_user_id, "receipt": migration.receipt}
            logger.info("Model-routing v2 authority active owner=%s revision=%s", boundary.owner_user_id, migration.authority.revision)
            result = {"status": "migrated", "revision": migration.authority.revision, "owner_user_id": boundary.owner_user_id, "receipt": migration.receipt}

    try:
        pending = _import_pending_provider(authority_repository, boundary)
    except ModelRoutingError as exc:
        logger.error("Bootstrap provider import deferred owner=%s kind=%s: %s", boundary.owner_user_id, exc.kind, exc)
        result["pending_provider"] = {"status": "deferred", "error_kind": exc.kind}
        return result
    if pending is not None:
        result["pending_provider"] = pending
        result["revision"] = pending["revision"]
    return result


def bootstrap_personal_model_routing() -> dict:
    """Cut over the personal owner; fail closed in distributed mode."""
    from runtime_guards import load_deployment_configuration

    deployment = load_deployment_configuration()
    if deployment.mode != "personal":
        logger.info("Model-routing bootstrap awaits owner enumeration in %s mode", deployment.mode)
        return {"status": "owner_enumeration_required", "mode": deployment.mode}
    return bootstrap_owner_model_routing(OwnerBoundary.create(PERSONAL_USER_ID))


__all__ = ["bootstrap_owner_model_routing", "bootstrap_personal_model_routing"]
