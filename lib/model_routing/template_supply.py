"""Converge installed provider accesses with their source templates.

Template matching, probe planning, face backfill, bundle transplant, renamed-
supply supersession, and atomic convergence passes delegate to pure Rust via
``_rust_bridge``; live probing, credential resolution, CAS, and scheduling stay here.
"""

from __future__ import annotations

import os
import threading
import time
from typing import Any

from lib.log import audit_log, get_logger
from lib.model_routing._rust_bridge import call as _rust_call
from lib.model_routing._rust_bridge import sync_document_in_place as _sync_doc
from lib.model_routing.domain import (
    ModelRoutingError,
    _extra_thinking_formats,
    _projection_inputs,
    _registered_dialects,
)
from lib.model_routing.model_defaults import current_model_defaults
from lib.model_routing.registration import _pricing_model_ids
from lib.provider.provider_headers import merge_header_layers

logger = get_logger(__name__)

_SERVED_VERDICTS = frozenset({"ok", "rate_limited"})
_PROBE_WORKERS = 8
_PROBE_TIMEOUT = 20

__all__ = [
    "poll_if_due", "probe_cell_connection_headers", "recipe_probe_entry",
    "start_template_supply_sync", "stop_template_supply_sync",
    "sync_template_supply", "trigger_template_supply_sync",
]


def _env_seconds(name: str, default: float, minimum: float, maximum: float) -> float:
    try:
        value = float(os.environ.get(name, str(default)))
    except (TypeError, ValueError):
        value = default
    return max(minimum, min(maximum, value))


_BOOT_DELAY = _env_seconds("TOFU_TEMPLATE_SUPPLY_SYNC_BOOT_DELAY", 240.0, 30.0, 3600.0)
_SYNC_INTERVAL = _env_seconds("TOFU_TEMPLATE_SUPPLY_SYNC_INTERVAL", 6.0 * 3600.0, 900.0, 86400.0)

_schedule_lock = threading.Lock()
_runtime_enabled = True
_next_sync_at: float | None = None
_force_sync = False
_schedule_generation = 0
_unroutable_reported: dict[str, tuple[str, ...]] = {}


def _disabled() -> bool:
    return os.environ.get("TOFU_TEMPLATE_SUPPLY_SYNC", "").strip() == "0"


def _dual_face_hosts() -> list[str]:
    from lib.llm_dispatch.provider_face import dual_face_hosts
    return sorted(dual_face_hosts())


def _find_template(document: dict, access: dict, templates: list[dict]) -> dict | None:
    return _rust_call("ts_find_template", {"document": document, "access": access, "templates": templates})


def _probe_plan(document: dict, access: dict, template: dict) -> tuple[str, str, dict, dict]:
    res = _rust_call("ts_probe_plan", {"document": document, "access": access, "template": template})
    return (str(res["url"]), str(res["protocol"]), dict(res["faces"]), dict(res["default_face_headers"]))


def _probe_transport_key(wire: str, url: Any, protocol: Any, headers: dict | None) -> tuple[str, str, str, tuple[tuple[str, str], ...]]:
    res = _rust_call("ts_probe_transport_key", {
        "wire": str(wire or ""), "url": str(url or ""),
        "protocol": str(protocol or ""), "headers": dict(headers or {}),
    })
    return (str(res[0]), str(res[1]), str(res[2]), tuple((str(k), str(v)) for k, v in res[3]))


def _missing_probe_recipes(document: dict, access: dict, template: dict) -> list[dict]:
    return list(_rust_call("ts_missing_probe_recipes", {
        "document": document, "access": access, "template": template, "dual_face_hosts": _dual_face_hosts(),
    }))


def recipe_probe_entry(recipe: dict) -> dict:
    """``build_probe_work`` model entry for one template recipe."""
    return dict(_rust_call("ts_recipe_probe_entry", {"recipe": recipe}))


def probe_cell_connection_headers(item: tuple, *, default_url: str, default_face_headers: dict | None) -> dict:
    """Connection headers one ``build_probe_work`` cell may send."""
    return dict(_rust_call("ts_probe_cell_connection_headers", {
        "item": list(item),
        "default_url": str(default_url or ""),
        "default_face_headers": None if default_face_headers is None else dict(default_face_headers),
    }))


def _serialize_cell_verdicts(verdicts: dict) -> list[list[Any]]:
    out = []
    for key, verdict in (verdicts or {}).items():
        if isinstance(key, tuple) and len(key) == 5:
            root, wire, url, proto, hdrs = key
            out.append([str(root), [str(wire), str(url), str(proto), [[str(k), str(v)] for k, v in (hdrs or ())]], str(verdict)])
    return out


def _backfill_request_faces(working: dict, access: dict, template: dict, stats: dict) -> bool:
    res = _rust_call("ts_backfill_request_faces", {
        "working": working, "access": access, "template": template,
        "stats": stats, "dual_face_hosts": _dual_face_hosts(),
    })
    _sync_doc(working, res["working"])
    stats.clear(); stats.update(res["stats"])
    return bool(res["changed"])


def _transplant(working: dict, access: dict, bundle: dict, verdicts: dict, stats: dict, unroutable: list, *, grantable_credentials: frozenset = frozenset()) -> bool:
    res = _rust_call("ts_transplant", {
        "working": working, "access": access, "bundle": bundle,
        "cell_verdicts": _serialize_cell_verdicts(verdicts),
        "stats": stats, "grantable_credentials": sorted(str(c) for c in grantable_credentials),
    })
    _sync_doc(working, res["working"])
    stats.clear(); stats.update(res["stats"])
    unroutable.extend((pair[0], pair[1]) for pair in (res.get("unroutable") or ()))
    return bool(res["changed"])


def _supersede_renamed_supply(working: dict, access: dict, template: dict, stats: dict, previous: dict | None = None) -> bool:
    if previous is not None:
        from lib.model_routing.registration import prepare_registration_document
        admitted = prepare_registration_document(working, previous=previous)
    else:
        admitted = working
    res = _rust_call("ts_supersede_renamed_supply", {
        "working": working, "access": access, "template": template, "stats": stats,
        "admitted": admitted, "dual_face_hosts": _dual_face_hosts(), "now": float(time.time()),
    })
    _sync_doc(working, res["working"])
    stats.clear(); stats.update(res["stats"])
    return bool(res["changed"])


def _resolve_api_key(repository, boundary, document: dict, access_id: str) -> tuple[str, dict]:
    """First enabled credential secret of the access -> (api_key, headers)."""
    from lib.model_routing.dispatch_adapter import decode_credential_secret

    for credential in document.get("credentials") or []:
        if not isinstance(credential, dict) or credential.get("provider_access_id") != access_id or not credential.get("enabled"):
            continue
        reference = str(credential.get("secret_reference") or "")
        if not reference:
            continue
        plaintext = repository.resolve_secret(boundary, reference)
        api_key, _oauth, headers = decode_credential_secret(plaintext, kind=str(credential.get("kind") or "api_key"))
        if api_key:
            return api_key, dict(headers or {})
    return "", {}


def _live_prober(
    *,
    base_url: str,
    protocol: str,
    faces: dict,
    api_key: str,
    extra_headers: dict,
    recipes: list[dict],
    default_face_headers: dict | None = None,
    inference_profile: dict | None = None,
) -> dict[str | tuple, str]:
    """Return recipe admission verdicts and exact per-cell serving evidence."""
    from lib.llm.cache_affinity import probe_affinity_headers
    from lib.observability import InstrumentedThreadPoolExecutor
    from lib.provider.provider_probe import build_probe_work, probe_one_cell

    provider = {"base_url": base_url, "protocol": protocol, "faces": faces, "inference_profile": dict(inference_profile or {})}
    work = build_probe_work(provider, [recipe_probe_entry(r) for r in recipes], [api_key])
    verdicts: dict[str | tuple, str] = {}
    with InstrumentedThreadPoolExecutor(max_workers=_PROBE_WORKERS, metric_pool="template-supply", thread_name_prefix="template-supply") as pool:
        futures = []
        for item in work:
            _idx, key, root, wire, _caps, url, proto = item[:7]
            face_headers = probe_cell_connection_headers(item, default_url=base_url, default_face_headers=default_face_headers)
            cell_profile = (item[7].get("inference_profile") or {}) if len(item) > 7 else {}
            sent_headers = {
                **probe_affinity_headers(cell_profile or inference_profile, protocol=proto),
                **merge_header_layers(face_headers, extra_headers),
            }
            evidence: list = []

            def observe(headers, evidence=evidence, root=root, wire=wire, url=url, proto=proto):
                evidence.append((root, *_probe_transport_key(wire, url, proto, headers)))

            try:
                futures.append((root, evidence, pool.submit(
                    probe_one_cell, url, key, wire, sent_headers, _PROBE_TIMEOUT,
                    protocol=proto, on_prepared_headers=observe,
                )))
            except Exception:
                verdicts.setdefault(root, "unknown")
        for root, evidence, future in futures:
            try:
                verdict, _detail = future.result()
            except Exception as err:
                logger.debug("_live_prober failure handled: %s", type(err).__name__)
                verdict = "unknown"
            if len(evidence) == 1 and verdicts.get(evidence[0]) != "ok":
                verdicts[evidence[0]] = verdict
            prev = verdicts.get(root)
            if prev not in _SERVED_VERDICTS and (verdict in _SERVED_VERDICTS or prev is None):
                verdicts[root] = verdict
    return verdicts


def _log_unroutable(identities: list) -> None:
    for access_id, identity in identities:
        with _schedule_lock:
            key = f"{access_id}:{identity}"
            if key in _unroutable_reported:
                continue
            _unroutable_reported[key] = ()
        logger.warning("template supply: %s has no routable connection for %s — skipped", access_id, identity)


def sync_template_supply(
    *,
    boundary=None,
    repository=None,
    prober=None,
    templates=None,
    provider_access_ids=None,
    backfill_only=False,
) -> dict:
    """One convergence pass over every template-matched installed access."""
    if boundary is None or repository is None:
        from lib.llm_dispatch.autodiscover_local import _runtime_context

        context = _runtime_context()
        if context is None:
            return {"added_offerings": 0, "added_deployments": 0, "accesses": {}, "skipped": "no_owner"}
        boundary, repository = context

    from lib.provider.provider_template_recipes import compile_provider_template_bundle, load_provider_templates

    if templates is None:
        templates = [r for r in load_provider_templates() if r.get("category") != "local" and (r.get("offering_recipes") or [])]
    prober = prober or _live_prober
    document = repository.get(boundary).document
    only_ids = ({str(v).strip() for v in provider_access_ids} - {""}) if provider_access_ids is not None else None
    matched: list[list[Any]] = []
    plans: list[list[Any]] = []

    for access in document.get("provider_accesses") or []:
        if not isinstance(access, dict) or (only_ids is not None and access.get("provider_access_id") not in only_ids):
            continue
        template = _find_template(document, access, templates)
        if template is None:
            continue
        aid = access["provider_access_id"]
        matched.append([aid, template])
        if backfill_only:
            continue
        missing = _missing_probe_recipes(document, access, template)
        if not missing:
            continue
        try:
            api_key, secret_headers = _resolve_api_key(repository, boundary, document, aid)
        except Exception as exc:
            logger.warning("template supply: credential resolve failed for %s: %s", aid, exc)
            continue
        if not api_key:
            logger.info("template supply: %s has no usable api-key credential — skipped", aid)
            continue
        base_url, protocol, faces, default_face_headers = _probe_plan(document, access, template)
        try:
            verdicts = prober(
                base_url=base_url, protocol=protocol, faces=faces, api_key=api_key,
                extra_headers=secret_headers, default_face_headers=default_face_headers,
                recipes=missing, inference_profile=template.get("inference_profile") or {},
            )
        except Exception as exc:
            logger.warning("template supply: probe failed for %s: %s", aid, exc)
            continue
        served = sorted(r["model_id"] for r in missing if verdicts.get(r["model_id"]) in _SERVED_VERDICTS)
        if not served:
            logger.info("template supply: %s — %d candidate recipes probed dead", aid, len(missing))
            continue
        try:
            bundle = compile_provider_template_bundle(template["key"], selected_model_ids=served, official_directory=document["models"])
        except Exception as exc:
            logger.warning("template supply: compile failed for %s: %s", template["key"], exc)
            continue
        plans.append([aid, bundle, _serialize_cell_verdicts(verdicts)])

    planned_creds = {row["credential_id"]: row for row in document.get("credentials", ()) if plans and row.get("credential_id")}
    bundle_models = [m for _a, b, _v in plans for m in (b.get("models") or ())]
    dual_hosts = _dual_face_hosts()
    defaults_payload = current_model_defaults().defaults_payload()
    extra_formats = _extra_thinking_formats()
    dialects = _registered_dialects()

    def _run_pass(previous: dict) -> dict:
        all_models = list(previous.get("models") or ()) + bundle_models
        return _rust_call("ts_apply_convergence_pass", {
            "previous": previous,
            "matched": matched,
            "plans": plans,
            "planned_credentials": planned_creds,
            "dual_face_hosts": dual_hosts,
            "now": float(time.time()),
            **defaults_payload,
            "extra_thinking_formats": extra_formats,
            **_projection_inputs({"models": all_models}),
            "pricing_model_ids": _pricing_model_ids(all_models),
            "registered_dialects": dialects,
        })

    if not plans:
        preview = _run_pass(document)
        if not preview["changed"]:
            stats = dict(preview["stats"])
            stats["revision"] = repository.get(boundary).revision
            return stats

    while True:
        authority = repository.get(boundary)
        res = _run_pass(authority.document)
        if res["changed"]:
            try:
                authority = repository.compare_and_swap(boundary, res["working"], expected_revision=authority.revision)
            except ModelRoutingError as exc:
                if getattr(exc, "kind", "") != "model_routing_revision_conflict":
                    raise
                continue
        stats = dict(res["stats"])
        unroutable = [(p[0], p[1]) for p in (res.get("unroutable") or ())]
        break

    stats["superseded_offerings"] = len(stats["superseded"])
    stats["revision"] = authority.revision
    _log_unroutable(unroutable)
    logger.info("template supply sync: %s", stats)
    audit_log(
        "provider_template_supply_synced",
        accesses={key: sorted(value) for key, value in stats["accesses"].items()},
        added_offerings=stats["added_offerings"],
        added_deployments=stats["added_deployments"],
        repaired_deployments=stats["repaired_deployments"],
        added_connections=stats["added_connections"],
        repaired_connections=stats["repaired_connections"],
        superseded_offerings=stats["superseded_offerings"],
        wire_conflicts=stats["wire_conflicts"],
        owner_user_id=boundary.owner_user_id,
        model_routing_revision=authority.revision,
    )
    try:
        from lib.llm_dispatch import reset_dispatcher
        reset_dispatcher()
    except Exception as exc:
        logger.error("template supply: dispatcher reset failed: %s", exc)
    return stats


def _wake_monitor() -> bool:
    try:
        from lib.llm_dispatch.health_local import wake_local_health_checker
        return bool(wake_local_health_checker())
    except Exception as exc:
        logger.debug("template supply: shared-monitor wake failed: %s", exc)
        return False


def poll_if_due(*, now: float | None = None, prober=None, boundary=None, repository=None) -> dict:
    """Run one due template-supply pass from the shared monitor thread."""
    global _next_sync_at, _force_sync
    if _disabled():
        return {"disabled": True, "scheduled": False, "next_poll_s": None}
    clock_now = time.monotonic() if now is None else float(now)
    with _schedule_lock:
        if not _runtime_enabled:
            return {"stopped": True, "scheduled": False, "next_poll_s": None}
        if _next_sync_at is None:
            _next_sync_at = clock_now + _BOOT_DELAY
        if clock_now < _next_sync_at and not _force_sync:
            return {"scheduled": False, "next_poll_s": _next_sync_at - clock_now}
        _force_sync = False
        _next_sync_at = clock_now + _SYNC_INTERVAL
    stats = sync_template_supply(boundary=boundary, repository=repository, prober=prober)
    stats["scheduled"] = True
    stats["next_poll_s"] = _SYNC_INTERVAL
    return stats


def trigger_template_supply_sync() -> bool:
    """Request an immediate pass after a template install/update."""
    global _next_sync_at, _force_sync, _schedule_generation
    if _disabled():
        return False
    with _schedule_lock:
        if not _runtime_enabled:
            return False
        _schedule_generation += 1
        _force_sync = True
        _next_sync_at = 0.0
    return _wake_monitor()


def start_template_supply_sync() -> bool:
    """Enable template-supply sync on the shared monitor."""
    global _runtime_enabled, _next_sync_at, _force_sync, _schedule_generation
    if _disabled():
        logger.info("template supply sync disabled via TOFU_TEMPLATE_SUPPLY_SYNC=0")
        return False
    with _schedule_lock:
        was_enabled = _runtime_enabled
        _runtime_enabled = True
        _schedule_generation += 1
        _force_sync = False
        _next_sync_at = time.monotonic() + _BOOT_DELAY
    from lib.llm_dispatch.health_local import start_local_health_checker, wake_local_health_checker

    started = start_local_health_checker()
    wake_local_health_checker()
    return bool(started or not was_enabled)


def stop_template_supply_sync() -> bool:
    """Disable template-supply sync; the shared monitor keeps running."""
    global _runtime_enabled, _next_sync_at, _force_sync, _schedule_generation
    with _schedule_lock:
        _runtime_enabled = False
        _schedule_generation += 1
        _force_sync = False
        _next_sync_at = None
    _wake_monitor()
    return True
