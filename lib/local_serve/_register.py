"""Publish a running managed endpoint into model-routing v2 (Rust-backed shaping)."""

from __future__ import annotations

from lib.identity import require_user_id
from lib.log import audit_log, get_logger
from lib.model_routing import (
    ModelRoutingError,
    ModelRoutingRepository,
    OwnerBoundary,
    delete_local_provider,
    upsert_local_provider,
)
from lib.proxy import register_no_proxy_url
from lib.runtime._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ["register_instance", "unregister_instance"]


def _provider_id(record: dict) -> str:
    return _rust_call("local_serve.register_provider_id", {"record": record})


def _boundary(record: dict) -> OwnerBoundary:
    return OwnerBoundary.create(
        require_user_id(record.get("owner_user_id"), context="managed local provider owner"),
        record.get("tenant_id") or "",
    )


def _rebuild_slots() -> None:
    from lib.llm_dispatch import reset_dispatcher

    reset_dispatcher()


def _default_discover(url: str):
    from lib.llm_dispatch.discovery import discover_models

    return discover_models(
        url, "", timeout=5, return_effective=True, quiet_not_found=True,
    )


def register_instance(
    record: dict, *, discover=None, rebuild=None, repository=None,
) -> dict:
    """Discover served models and upsert one owner-scoped v2 bundle."""
    prep = _rust_call("local_serve.register_prepare", {"record": record})
    if not prep.get("ok"):
        return prep
    base_url = prep["base_url"]
    try:
        boundary = _boundary(record)
    except (TypeError, ValueError) as exc:
        return {"ok": False, "error": "实例缺少有效 owner_user_id: %s" % exc}
    register_no_proxy_url(base_url)
    try:
        models, effective = (discover or _default_discover)(base_url)
    except Exception as exc:
        logger.debug("[LocalServe] served-model discovery failed: %s", exc, exc_info=True)
        return {"ok": False, "error": "模型发现失败: %s" % exc}
    plan = _rust_call("local_serve.register_upsert_plan", {
        "record": record, "models_count": len(models or ()),
    })
    if not plan.get("ok"):
        return plan
    provider_id = plan["provider_id"]
    try:
        mutation = upsert_local_provider(
            repository or ModelRoutingRepository(), boundary,
            provider_id=provider_id, display_name=plan["display_name"],
            base_url=effective, models=models,
        )
    except ModelRoutingError as exc:
        logger.error(
            "[LocalServe] model-routing registration failed owner=%s provider=%s: %s",
            boundary.owner_user_id, provider_id, exc, exc_info=True,
        )
        return {"ok": False, "error": "模型路由注册失败: %s" % exc}
    if mutation.changed:
        try:
            (rebuild or _rebuild_slots)()
        except Exception as exc:
            logger.error("[LocalServe] slot rebuild failed: %s", exc, exc_info=True)
    audit_log(
        "local_serve_registered", engine=record.get("engine"), endpoint=effective,
        n_models=len(models), instance=record.get("id"),
        owner_user_id=boundary.owner_user_id,
        model_routing_revision=mutation.authority.revision,
    )
    return _rust_call("local_serve.register_result", {
        "provider_id": provider_id, "n_models": len(models),
        "effective_url": effective, "model_routing_revision": mutation.authority.revision,
        "changed": mutation.changed,
    })


def unregister_instance(record: dict, *, rebuild=None, repository=None) -> dict:
    """Remove exactly the managed instance's owner-scoped v2 provider."""
    try:
        boundary = _boundary(record)
    except (TypeError, ValueError) as exc:
        return {"ok": False, "error": "实例缺少有效 owner_user_id: %s" % exc}
    provider_id = _rust_call("local_serve.unregister_plan", {"record": record})["provider_id"]
    try:
        mutation = delete_local_provider(
            repository or ModelRoutingRepository(), boundary, provider_id=provider_id,
        )
    except ModelRoutingError as exc:
        logger.error(
            "[LocalServe] model-routing removal failed owner=%s provider=%s: %s",
            boundary.owner_user_id, provider_id, exc, exc_info=True,
        )
        return {"ok": False, "error": str(exc)}
    if mutation.changed:
        try:
            (rebuild or _rebuild_slots)()
        except Exception as exc:
            logger.error("[LocalServe] slot rebuild failed: %s", exc, exc_info=True)
        audit_log(
            "local_serve_unregistered", instance=record.get("id"),
            provider_id=provider_id, owner_user_id=boundary.owner_user_id,
            model_routing_revision=mutation.authority.revision,
        )
    return _rust_call("local_serve.unregister_result", {
        "changed": mutation.changed, "provider_id": provider_id,
        "model_routing_revision": mutation.authority.revision,
    })
