"""Import the provider authority carried by an internal export.

Bundle validation and import planning delegate to pure Rust via ``_rust_bridge``;
filesystem I/O and repository CAS remain here.
"""

from __future__ import annotations

import os

from lib.config_dir import config_path
from lib.log import get_logger
from lib.model_routing._rust_bridge import call as _rust_call

from .domain import ModelRoutingError, _extra_thinking_formats, empty_document
from .repository import ModelRoutingRepository, OwnerBoundary

logger = get_logger(__name__)

CONTRACT_VERSION = "tofu.carried-model-routing/v1"
_FILENAME = "carried_model_routing.json"
_MAX_BUNDLE_BYTES = 64 * 1024 * 1024


def carried_path() -> str:
    return config_path(_FILENAME)


def read_carried_bundle(path: str | None = None) -> dict | None:
    """Return the validated bundle, or None when no export carried one."""
    target = path or carried_path()
    try:
        with open(target, "rb") as handle:
            raw = handle.read(_MAX_BUNDLE_BYTES + 1)
    except FileNotFoundError:
        return None
    if len(raw) > _MAX_BUNDLE_BYTES:
        raise ModelRoutingError("carried provider bundle is too large", kind="carried_model_routing_invalid")
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise ModelRoutingError("carried provider bundle is not valid JSON", kind="carried_model_routing_invalid") from exc
    return dict(_rust_call("carried_parse_bundle", {"raw_text": text}))


def import_carried_model_routing(
    repository: ModelRoutingRepository,
    boundary: OwnerBoundary,
    *,
    path: str | None = None,
) -> dict | None:
    """Import into an inactive authority; return a receipt or None."""
    bundle = read_carried_bundle(path)
    if bundle is None:
        return None
    if repository.get(boundary).revision:
        logger.info("Carried provider bundle left unimported: owner=%s already has an active model-routing authority", boundary.owner_user_id)
        return {"status": "skipped_active_authority", "owner_user_id": boundary.owner_user_id}

    from .model_defaults import current_model_defaults

    prepared = _rust_call("carried_prepare_import", {
        "bundle": bundle,
        **current_model_defaults().defaults_payload(),
        "extra_thinking_formats": _extra_thinking_formats(),
    })
    for reference, plaintext in prepared["secret_writes"]:
        repository.put_secret(boundary, plaintext, secret_reference=reference)
    committed = repository.compare_and_swap(boundary, prepared["document"], expected_revision=0)
    target = path or carried_path()
    try:
        os.unlink(target)
    except OSError as exc:
        logger.warning("Could not remove imported provider bundle %s: %s", target, exc)
    logger.info(
        "Imported carried provider authority owner=%s revision=%s providers=%d credentials=%d",
        boundary.owner_user_id, committed.revision, prepared["provider_count"], prepared["secret_count"],
    )
    return {
        "status": "imported_carried_authority",
        "owner_user_id": boundary.owner_user_id,
        "revision": committed.revision,
        "providers": prepared["provider_count"],
        "credentials": prepared["secret_count"],
    }


__all__ = ["CONTRACT_VERSION", "carried_path", "read_carried_bundle", "import_carried_model_routing", "empty_document"]
