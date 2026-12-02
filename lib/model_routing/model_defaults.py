"""Install declared Model defaults; provider facts never become defaults.

Single-path pure-Rust authority via ``lib.model_routing._rust_bridge`` (absolute
imports so isolated snapshot tests that copy this file keep working).
"""

from __future__ import annotations

from collections.abc import Iterable, Mapping
import copy
from dataclasses import dataclass
from functools import lru_cache
from typing import Any

from lib.model_routing._rust_bridge import call as _rust_call
from lib.model_routing._rust_bridge import daemon_generation as _daemon_generation

from .display_names import resolve_display_name
from .domain import ModelRef
from .generated_inference_defaults import DEFAULTS_JSON
from .inference import profile_from_metadata

# Developer facts a respelling borrows from its one catalog entry.
OFFICIAL_MODEL_FACTS = (
    "capabilities",
    "context_window",
    "quality_rank",
    "inference_profile",
    "list_pricing",
)


def _spelling_key(model_id: str) -> str:
    return str(_rust_call("spelling_key", {"model_id": str(model_id)}))


def spelling_identity(creator_id: str, model_id: str) -> tuple[str, str]:
    """Same-creator key of spellings differing only in case and separators."""
    pair = _rust_call(
        "spelling_identity",
        {"creator_id": str(creator_id), "model_id": str(model_id)},
    )
    return (pair[0], pair[1])


def index_spelling_identities(
    rows: Iterable[Mapping],
) -> dict[tuple[str, str], list[Mapping]]:
    """Group catalog rows by spelling identity, one row per exact identity."""
    pairs = _rust_call(
        "index_spelling_identities",
        {"rows": [dict(row) for row in rows]},
    )
    return {(key[0], key[1]): items for key, items in pairs}


def unique_spelling_row(
    index: Mapping, creator_id: str | None, model_id: str
) -> Mapping | None:
    """The one indexed entry of *creator_id* sharing *model_id*'s spelling key, else None."""
    if not creator_id:
        return None
    flat_rows = [row for group in index.values() for row in group]
    return _rust_call(
        "unique_spelling_row",
        {
            "rows": flat_rows,
            "creator_id": creator_id,
            "model_id": str(model_id),
        },
    )


@dataclass(frozen=True, slots=True)
class ModelDefaults:
    """Validated defaults of one imported source revision, cached in Rust."""

    source: str
    digest: str
    _gen: int

    def defaults_payload(self) -> dict[str, Any]:
        if _daemon_generation() == self._gen:
            return {"defaults_digest": self.digest}
        _rust_call("register_defaults", {"source": self.source})
        object.__setattr__(self, "_gen", _daemon_generation())
        return {"defaults_digest": self.digest}

    def resolve(self, ref: ModelRef) -> tuple[dict, tuple[dict, ...]] | None:
        res = _rust_call(
            "model_defaults_resolve",
            {
                **self.defaults_payload(),
                "creator_id": ref.creator_id,
                "model_id": ref.model_id,
            },
        )
        if res is None:
            return None
        return (res["profile"], tuple(res["previous"]))


@lru_cache(maxsize=1)
def _profiles(source: str) -> ModelDefaults:
    res = _rust_call("register_defaults", {"source": source})
    return ModelDefaults(
        source=source,
        digest=str(res["digest"]),
        _gen=_daemon_generation(),
    )


def current_model_defaults() -> ModelDefaults:
    """Return defaults belonging to this process's imported schema/compiler."""
    return _profiles(DEFAULTS_JSON)


def has_exact_model_defaults(model: dict) -> bool:
    """Whether maintained knowledge names this Creator/Model identity."""
    return current_model_defaults().resolve(ModelRef.from_value(model)) is not None


def apply_model_defaults(
    model: dict,
    *,
    baseline: dict | None = None,
    profiles: ModelDefaults | None = None,
) -> bool:
    """Fill missing declared fields without overriding owner edits."""
    if profiles is None:
        profiles = current_model_defaults()
    res = _rust_call(
        "apply_model_defaults",
        {
            **profiles.defaults_payload(),
            "model": dict(model),
            "baseline": None if baseline is None else dict(baseline),
        },
    )
    changed = bool(res["changed"])
    if changed and "inference_profile" in res["model"]:
        model["inference_profile"] = res["model"]["inference_profile"]
    return changed


def official_model_directory(templates: list[dict]) -> list[dict]:
    """Compile developer-owned catalog seeds once for all provider templates."""
    from lib.model_catalog._creator_identity import brand_family
    from lib.provider.provider_template_recipes import provider_from_template
    from .migration import plan_legacy_migration

    rows = {}
    for template in templates:
        if template.get("category") != "official":
            continue
        creator = brand_family(template.get("brand") or template["key"])
        provider = provider_from_template(template, template["key"])
        plan = plan_legacy_migration({"providers": [provider]})
        recipes = {r["model_id"]: r for r in template["offering_recipes"]}
        for source in plan.document["models"]:
            if source["creator_id"] != creator:
                continue
            model = copy.deepcopy(source)
            recipe = recipes.get(model["model_id"], {})
            if not recipe.get("context_window"):
                from lib.model_info._context import context_profile

                window = context_profile(model["model_id"]).get("window")
                if isinstance(window, int) and window > 0:
                    model["context_window"] = window
            declared = profile_from_metadata(recipe, source="official")
            if declared:
                model["inference_profile"] = declared
            apply_model_defaults(model)
            rows.setdefault((model["creator_id"], model["model_id"]), model)
    return list(rows.values())


def maintained_media_directory() -> list[dict]:
    """Model rows for every identity with maintained official media facts."""
    from lib.model_info._context import context_profile
    from lib.model_info.capability_taxonomy import MODEL_KINDS
    from lib.model_info.media_facts import (
        maintained_media_facts,
        maintained_media_identities,
    )
    from .migration import _DEFAULT_CONTEXT_WINDOW, _quality_rank, model_lifecycle

    task_capabilities = {
        str(kind["id"]): list(kind["capabilities"]) for kind in MODEL_KINDS
    }
    rows = []
    for creator_id, model_id in maintained_media_identities():
        kind = maintained_media_facts(creator_id, model_id)["kind"]
        context = context_profile(model_id)
        row = {
            "creator_id": creator_id,
            "model_id": model_id,
            "display_name": resolve_display_name(model_id),
            "capabilities": task_capabilities[kind],
            "context_window": (
                context["window"]
                if context.get("source") == "vendor_official"
                else _DEFAULT_CONTEXT_WINDOW
            ),
            "quality_rank": _quality_rank({}),
            "lifecycle": model_lifecycle(model_id),
            "inference_profile": {"reasoning": {"support": "unsupported"}},
        }
        apply_model_defaults(row)
        rows.append(row)
    return rows


_DRAFT_STATES = frozenset({"pending_metadata", "pending_validation"})


def converge_media_kinds(document: dict) -> list[str]:
    """Give unevidenced drafts the kind their maintained media facts state."""
    from lib.model_info.capability_taxonomy import MODEL_KINDS, model_kind
    from lib.model_info.media_facts import maintained_media_facts
    from .offering_metadata import inherited_model_fields

    task_capabilities = {
        str(kind["id"]): list(kind["capabilities"]) for kind in MODEL_KINDS
    }
    explicit = {
        (row["model"]["creator_id"], row["model"]["model_id"])
        for row in document.get("offerings", [])
        if row.get("model") and "capabilities" not in inherited_model_fields(row)
    }
    converged = []
    for row in document.get("models", []):
        if (
            row.get("registration_state") not in _DRAFT_STATES
            or row.get("registration_metadata") is not None
            or (row["creator_id"], row["model_id"]) in explicit
        ):
            continue
        facts = maintained_media_facts(row["creator_id"], row["model_id"])
        if facts is None or model_kind(row["capabilities"]) == facts["kind"]:
            continue
        row["capabilities"] = task_capabilities[facts["kind"]]
        row.setdefault("inference_profile", {"reasoning": {"support": "unsupported"}})
        converged.append(row["model_id"])
    return converged
