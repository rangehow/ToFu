"""World model catalogue sync into the owner model-routing authority.

Catalog assembly, gap screening, retired-model pruning, and atomic metadata
repair delegate to pure Rust via ``_rust_bridge``.
"""

from __future__ import annotations

from lib.log import get_logger
from lib.model_routing._rust_bridge import call as _rust_call

from .display_names import price_names_digest
from .domain import (
    _extra_thinking_formats,
    _media_facts_for,
    _projection_inputs,
    _registered_dialects,
)
from .metadata_migration import (
    _historical_csync_contexts,
    cutover_generated_model_contexts,
)
from .model_defaults import (
    current_model_defaults,
    maintained_media_directory,
    official_model_directory,
)
from .registration import _pricing_model_ids

logger = get_logger(__name__)


def _compile_world_catalog(templates: list[dict]) -> tuple[list[dict], list[dict], dict]:
    """Compile every non-local template once: creators, Models and supply."""
    from lib.provider.provider_template_recipes import (
        ProviderTemplateRecipeError,
        compile_provider_template_bundle,
    )

    directory = official_model_directory(templates)
    media_directory = maintained_media_directory()
    compiled_bundles = []
    for template in templates:
        if template.get("category") == "local":
            continue
        try:
            bundle = compile_provider_template_bundle(
                template["key"], official_directory=directory, _templates=templates,
            )
        except ProviderTemplateRecipeError as exc:
            logger.warning("world catalogue: skipping template %s: %s", template["key"], exc)
            continue
        compiled_bundles.append([template["key"], bundle])
    assembled = _rust_call("wc_assemble_catalog", {
        "directory": directory,
        "media_directory": media_directory,
        "compiled_bundles": compiled_bundles,
    })
    supply = {(c, m): entries for c, m, entries in assembled["supply"]}
    return list(assembled["creators"]), list(assembled["models"]), supply


def _world_catalog_rows(templates: list[dict]) -> tuple[list[dict], list[dict]]:
    """Union of (creators, models) rows compiled from all known templates."""
    creators, models, _supply = _compile_world_catalog(templates)
    return creators, models


def _adopt_declared_name(model: dict, template_row: dict | None) -> bool:
    """Replace a catalog-derived display name with the policy's name."""
    res = _rust_call("wc_adopt_declared_name", {
        "model": dict(model),
        "template_row": None if template_row is None else dict(template_row),
        "price_names_digest": price_names_digest(),
    })
    if res["changed"]:
        model["display_name"] = res["model"]["display_name"]
    return bool(res["changed"])


def _retired_model_keys(templates: list[dict]) -> set[str]:
    return set(_rust_call("wc_retired_model_keys", {"templates": list(templates)}))


def _official_directory(templates: list[dict]) -> list[dict]:
    return official_model_directory(templates)


def _prepare_catalog_sync(current: dict, creators: list[dict], models: list[dict], templates: list[dict]) -> dict:
    catalog_stub = {"models": models}
    return dict(_rust_call("wc_prepare_sync", {
        "current": current,
        "creators": creators,
        "models": models,
        "templates": templates,
        **current_model_defaults().defaults_payload(),
        "extra_thinking_formats": _extra_thinking_formats(),
        **_projection_inputs(catalog_stub),
        "pricing_model_ids": _pricing_model_ids(models),
        "registered_dialects": _registered_dialects(),
    }))


def withheld_catalog_models(templates: list[dict]) -> list[dict]:
    """Compiled catalogue Models the sync withholds, with missing facts and supply."""
    creators, models, supply = _compile_world_catalog(templates)
    prep = _prepare_catalog_sync({}, creators, models, templates)
    return [
        {
            "creator_id": row["creator_id"],
            "model_id": row["model_id"],
            "missing": row["missing"],
            "supply": supply.get((row["creator_id"], row["model_id"]), []),
        }
        for row in prep["withheld"]
    ]


def sync_world_model_catalog(*, boundary=None, repository=None) -> dict:
    """Insert missing Models and repair absent metadata/exact pending identities."""
    if boundary is None or repository is None:
        from lib.llm_dispatch.autodiscover_local import _runtime_context

        context = _runtime_context()
        if context is None:
            return {"added": 0, "creators_added": 0, "skipped": "no_owner"}
        boundary, repository = context

    from lib.provider.provider_template_recipes import load_provider_templates

    templates = load_provider_templates()
    creators, models = _world_catalog_rows(templates)
    current = repository.get(boundary)
    prep = _prepare_catalog_sync(current.document, creators, models, templates)
    publishable = prep["publishable_models"]
    retired_keys = sorted(_retired_model_keys(templates))
    unmarked = bool(prep["unmarked_offerings"])
    defaulted = bool(prep["defaulted_models"])
    receipt = repository.migration_receipt(boundary) if (unmarked or defaulted) else None
    legacy_receipt = receipt if unmarked else None
    generated = cutover_generated_model_contexts(current.document, receipt) if defaulted else set()
    official_dir = _official_directory(templates) if generated else []
    defaults_payload = current_model_defaults().defaults_payload()
    extra_formats = _extra_thinking_formats()
    p_digest = price_names_digest()
    gen_list = [[c, m] for c, m in sorted(generated)]

    def _run_pass(working: dict) -> dict:
        all_models = list(working.get("models") or ()) + list(publishable)
        return _rust_call("wc_apply_sync_pass", {
            "working": working,
            "creators": creators,
            "models": publishable,
            "templates": templates,
            "retired_keys": retired_keys,
            "legacy_receipt": legacy_receipt,
            "historical_contexts": _historical_csync_contexts(working),
            "generated_contexts": gen_list,
            "official_directory": official_dir,
            "cutover_receipt_id": prep["cutover_receipt_id"],
            "context_repair_pending": bool(prep["context_repair_pending"]),
            **defaults_payload,
            "extra_thinking_formats": extra_formats,
            "price_names_digest": p_digest,
            "media_facts": _media_facts_for(all_models),
        })

    preview = _run_pass(current.document)
    if not preview["changed"]:
        return {"added": 0, "creators_added": 0, "pruned": 0, "revision": current.revision}

    last_res = preview

    def _mutate(working: dict):
        nonlocal last_res
        last_res = _run_pass(working)
        return last_res["document"] if last_res["changed"] else None

    authority = repository.mutate(boundary, _mutate)
    summary = {**last_res["summary"], "revision": authority.revision}
    logger.info("world catalogue sync: %s", summary)
    if last_res["repaired_contexts"]:
        logger.info("world catalogue sync: cutover-generated Model contexts repaired: %s", last_res["repaired_contexts"])
    if last_res["converged_kinds"]:
        logger.info("world catalogue sync: draft media kinds converged: %s", last_res["converged_kinds"])
    return summary


__all__ = ["sync_world_model_catalog", "withheld_catalog_models"]
