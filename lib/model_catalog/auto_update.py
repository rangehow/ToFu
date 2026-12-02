"""Scheduled one-pass model intelligence update: registry, prices, scores."""

from __future__ import annotations

import time

from lib.error_envelope import _rust_bridge as _bridge
from lib.identity import PrincipalContext
from lib.log import audit_log, get_logger
from lib.model_routing import ModelRoutingRepository, OwnerBoundary

from .aa import refresh_scores, refresh_when_stale
from .aa_key import resolve_effective_key
from .openrouter import fill_document_list_pricing, refresh_pricing_block

logger = get_logger(__name__)
MODEL_INTELLIGENCE_UPDATE_MAX_RUNTIME = 300
_MAX_APPLIED_KEYS_IN_SUMMARY = 32
__all__ = ["MODEL_INTELLIGENCE_UPDATE_MAX_RUNTIME", "run_model_intelligence_update", "warm_routing_speed_evidence"]


def warm_routing_speed_evidence(*, owner_user_id: int, repository: ModelRoutingRepository | None = None) -> str:
    repository = repository or ModelRoutingRepository()
    api_key, _source, _hint = resolve_effective_key(repository, OwnerBoundary.create(owner_user_id))
    return refresh_when_stale(api_key) if api_key else "no_key"


def _pricing_phase(repository, boundary) -> dict:
    models = [dict(row) for row in repository.get(boundary).document["models"]]
    block = refresh_pricing_block(models)
    applied: list[str] = []
    if block.get("status") == "ok" and block.get("fillable"):
        holder: dict[str, list[str]] = {"applied": []}

        def mutation(working: dict) -> dict:
            holder["applied"] = fill_document_list_pricing(working, block["fillable"])
            return working

        repository.mutate(boundary, mutation)
        applied = holder["applied"]
    return dict(_bridge.call("mc_au_format_pricing_report", {"block": block, "applied": applied}, sanitize=True))


def _scores_phase(repository, boundary) -> dict:
    api_key, key_source, key_hint = resolve_effective_key(repository, boundary)
    if not api_key:
        return {"status": "no_key", "scores": 0}
    models = [dict(row) for row in repository.get(boundary).document["models"]]
    block = refresh_scores(models, api_key=api_key, key_source=key_source, key_hint=key_hint)
    return dict(_bridge.call("mc_au_format_scores_report", {"block": block, "key_source": key_source}, sanitize=True))


def run_model_intelligence_update(
    *, principal: PrincipalContext, max_runtime: int = MODEL_INTELLIGENCE_UPDATE_MAX_RUNTIME,
    repository: ModelRoutingRepository | None = None,
) -> dict:
    if not isinstance(principal, PrincipalContext) or "providers" not in principal.scopes:
        raise PermissionError("model intelligence update requires providers scope")
    boundary = OwnerBoundary.create(principal.require_owner(context="model intelligence update"))
    repository = repository or ModelRoutingRepository()
    deadline = float(_bridge.call("mc_au_compute_budget", {"max_runtime": max_runtime, "now_monotonic": time.monotonic()})["deadline"])

    from lib.model_routing.world_catalog import sync_world_model_catalog
    from lib.provider.provider_template_feed import refresh_now
    from .registration_research import run_registration_research

    summary: dict = {"ok": True}
    try:
        summary["templates"] = refresh_now(max_runtime=max(1, deadline - time.monotonic()))
    except Exception as exc:
        logger.warning("[ModelIntelligence] template refresh failed (%s)", type(exc).__name__)
        summary["templates"] = {"ok": False, "status": "unavailable"}
    try:
        catalog = sync_world_model_catalog(boundary=boundary, repository=repository)
        summary["catalog"] = dict(_bridge.call("mc_au_format_catalog_report", {"catalog": catalog}, sanitize=True))
    except Exception as exc:
        logger.warning("[ModelIntelligence] auto-update catalogue sync failed: %s", exc)
        summary["catalog"] = dict(_bridge.call("mc_au_format_phase_error", {"error": str(exc)}))

    def registration_phase(repo, bnd):
        return run_registration_research(repo, bnd, deadline=deadline)

    for name, phase in (("pricing", _pricing_phase), ("registration", registration_phase), ("scores", _scores_phase)):
        if time.monotonic() >= deadline:
            summary[name] = {"status": "skipped", "reason": "deadline"}
            continue
        try:
            summary[name] = phase(repository, boundary)
        except Exception as exc:
            logger.warning("[ModelIntelligence] auto-update %s failed: %s", name, exc)
            summary[name] = dict(_bridge.call("mc_au_format_phase_error", {"error": str(exc)}))

    audit_log("model_intelligence_auto_update", **_bridge.call("mc_au_audit_fields", {"summary": summary}, sanitize=True))
    return summary
