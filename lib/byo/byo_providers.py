"""Legacy owner-scoped BYO repository retained for one-way v2 migration (pure-Rust backed)."""

from __future__ import annotations

from dataclasses import dataclass
import secrets
import time
from typing import Optional

from lib.identity import require_user_id
from lib.log import audit_log, get_logger
from lib.provider.provider_headers import sanitise_extra_headers
from lib.secret_envelope import open_secret, seal_secret, secret_hint
from lib.server_boot._tail_bridge import call as _tail_call
from lib.storage.service import get_storage_client

logger = get_logger(__name__)
__all__ = [
    "ResolvedModel", "create_provider", "delete_provider", "get_provider", "get_public",
    "list_providers", "redact", "resolve_model_string", "sanitise_extra_headers",
    "touch_provider", "update_provider",
]
_SECRET_PURPOSE = "byo-provider-api-key"


@dataclass(frozen=True, slots=True)
class ResolvedModel:
    model_id: str
    provider: Optional[dict]


def _boundary(owner_user_id: int, tenant_id: str | None) -> dict[str, object]:
    return {"owner_user_id": require_user_id(owner_user_id, context="BYO provider owner"), "tenant_id": str(tenant_id or "").strip()}


def _seal_key(key: str, owner_user_id: int, record_id: str) -> str:
    return seal_secret(key, purpose=_SECRET_PURPOSE, owner_user_id=owner_user_id, record_id=record_id) if key else ""


def _normalize_models(models: list) -> list[dict]:
    from lib.model_registration import normalize_model_entry
    out: list[dict] = []
    for index, model in enumerate(models):
        try:
            out.append(normalize_model_entry(model, reject_legacy_cost=True))
        except ValueError as exc:
            raise ValueError(f"models[{index}]: {exc}") from exc
    return out


def _check_egress(url: str) -> str:
    from lib.byo.byo_egress import EgressDenied, validate_egress_url
    try:
        validate_egress_url(url)
    except EgressDenied as exc:
        raise ValueError(str(exc)) from exc
    return url


def _validate_base_url(value: str) -> str:
    return _check_egress(str(_tail_call("byo.validate_base_url_syntax", {"base_url": value}, sanitize=True, strict=False)))


def _validate_thinking_format(value) -> str:
    if value is None or value == "":
        return ""
    if not isinstance(value, str):
        raise ValueError("thinking_format must be a string")
    from lib.llm_dispatch.provider_registry import is_valid_thinking_format
    from lib.llm_dispatch.slot import THINKING_FORMATS
    normalized = value.strip()
    if not is_valid_thinking_format(normalized):
        raise ValueError("thinking_format=%r is not one of %s (nor a registered tofu.providers plugin dialect)" % (value, sorted(THINKING_FORMATS)))
    return normalized


def _register_models(provider_id: str, models: list[dict]) -> None:
    from lib.model_registration import clear_provider_models, register_model
    clear_provider_models(provider_id)
    for model in models:
        register_model(model, provider_id=provider_id)


def _internal_document(row: dict) -> dict:
    doc = dict(row)
    ct = str(doc.pop("api_key_ciphertext", "") or "")
    doc["api_key"] = open_secret(ct, purpose=_SECRET_PURPOSE, owner_user_id=int(doc["owner_user_id"]), record_id=str(doc["id"])) if ct else ""
    return doc


def redact(row: dict) -> dict:
    raw = str(row.get("api_key", "") or "") if isinstance(row, dict) else ""
    return dict(_tail_call("byo.redact_provider", {"row": dict(row), "key_hint": secret_hint(raw) if raw else None}, sanitize=True, strict=False))


def list_providers(owner_user_id: int, *, tenant_id: str | None = None) -> list[dict]:
    return [redact(dict(r)) for r in get_storage_client().query("provider.list", _boundary(owner_user_id, tenant_id))]


def get_provider(provider_id: str, owner_user_id: int, *, tenant_id: str | None = None) -> Optional[dict]:
    row = get_storage_client().query("provider.get", {**_boundary(owner_user_id, tenant_id), "provider_id": str(provider_id or "").strip()})
    if row is None:
        return None
    doc = _internal_document(dict(row))
    _register_models(doc["id"], doc.get("models") or [])
    return doc


def get_public(provider_id: str, owner_user_id: int, *, tenant_id: str | None = None) -> Optional[dict]:
    row = get_provider(provider_id, owner_user_id, tenant_id=tenant_id)
    return None if row is None else redact(row)


def create_provider(
    *, owner_user_id: int, name: str, base_url: str, api_key: str, models: list,
    extra_headers: Optional[dict] = None, thinking_format: str = "", tenant_id: str | None = None,
) -> dict:
    boundary = _boundary(owner_user_id, tenant_id)
    valid = _tail_call("byo.validate_provider_create", {
        "name": name, "base_url": base_url, "api_key": api_key, "models": models, "thinking_format": thinking_format,
    }, sanitize=True, strict=False)
    normalized_url = _check_egress(str(valid["base_url"]))
    normalized_key = str(valid["api_key"])
    normalized_models = _normalize_models(models)
    normalized_headers, header_error = sanitise_extra_headers(extra_headers)
    if header_error:
        raise ValueError(header_error)
    normalized_thinking = _validate_thinking_format(thinking_format)
    provider_id = "prov_" + secrets.token_hex(8)
    row = get_storage_client(write=True).command(
        "provider.create", {
            **boundary, "provider_id": provider_id, "name": valid["name"], "base_url": normalized_url,
            "api_key_ciphertext": _seal_key(normalized_key, int(boundary["owner_user_id"]), provider_id),
            "key_hint": secret_hint(normalized_key), "models": normalized_models,
            "extra_headers": normalized_headers, "thinking_format": normalized_thinking, "created_at": time.time(),
        }, f"provider.create:{provider_id}")
    if row is None:
        raise RuntimeError("provider creation did not return a row")
    doc = _internal_document(dict(row))
    _register_models(provider_id, normalized_models)
    audit_log("byo_provider_created", provider_id=provider_id, owner_user_id=boundary["owner_user_id"],
              tenant_id=boundary["tenant_id"], base_url=normalized_url, model_count=len(normalized_models))
    return doc


def update_provider(provider_id: str, owner_user_id: int, *, tenant_id: str | None = None, **fields) -> bool:
    valid = _tail_call("byo.validate_provider_update", {"fields": fields}, sanitize=True, strict=False)
    boundary = _boundary(owner_user_id, tenant_id)
    updates: dict[str, object] = {}
    if "name" in valid:
        updates["name"] = valid["name"]
    if "base_url" in valid:
        updates["base_url"] = _check_egress(str(valid["base_url"]))
    if "api_key" in valid:
        key = str(valid["api_key"])
        updates["api_key_ciphertext"] = _seal_key(key, int(boundary["owner_user_id"]), provider_id)
        updates["key_hint"] = secret_hint(key)
    if valid.get("has_models"):
        updates["models"] = _normalize_models(fields["models"])
    if "extra_headers" in fields:
        headers, error = sanitise_extra_headers(fields["extra_headers"])
        if error:
            raise ValueError(error)
        updates["extra_headers"] = headers
    if "thinking_format" in valid:
        updates["thinking_format"] = _validate_thinking_format(fields["thinking_format"])
    if "disabled" in valid:
        updates["disabled"] = valid["disabled"]
    if not updates:
        return get_provider(provider_id, owner_user_id, tenant_id=tenant_id) is not None
    row = get_storage_client(write=True).command(
        "provider.update", {**boundary, "provider_id": str(provider_id or "").strip(), "updates": updates, "updated_at": time.time()},
        f"provider.update:{provider_id}:{secrets.token_hex(8)}")
    if row is None:
        return False
    if "models" in updates:
        _register_models(provider_id, updates["models"])
    audit_log("byo_provider_updated", provider_id=provider_id, owner_user_id=boundary["owner_user_id"], fields=sorted(fields))
    return True


def delete_provider(provider_id: str, owner_user_id: int, *, tenant_id: str | None = None) -> bool:
    boundary = _boundary(owner_user_id, tenant_id)
    res = get_storage_client(write=True).command(
        "provider.delete", {**boundary, "provider_id": str(provider_id or "").strip()},
        f"provider.delete:{provider_id}:{secrets.token_hex(8)}")
    deleted = bool(res and res.get("deleted"))
    if deleted:
        from lib.model_registration import clear_provider_models
        clear_provider_models(provider_id)
        audit_log("byo_provider_deleted", provider_id=provider_id, owner_user_id=boundary["owner_user_id"])
    return deleted


def touch_provider(provider_id: str, owner_user_id: int, *, tenant_id: str | None = None) -> None:
    if provider_id:
        get_storage_client(write=True).command(
            "provider.touch", {**_boundary(owner_user_id, tenant_id), "provider_id": provider_id, "used_at": time.time()}, None)


def resolve_model_string(model: str, owner_user_id: int, *, tenant_id: str | None = None) -> Optional[ResolvedModel]:
    parsed = _tail_call("byo.parse_model_string", {"model": model}, sanitize=True, strict=False)
    if parsed["kind"] == "plain":
        return ResolvedModel(model_id=str(parsed["model_id"]), provider=None)
    if parsed["kind"] != "provider":
        return None
    row = get_provider(str(parsed["provider_id"]), owner_user_id, tenant_id=tenant_id)
    return None if row is None or row.get("disabled") else ResolvedModel(model_id=str(parsed["model_id"]), provider=row)
