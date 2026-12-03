"""OpenRouter pricing enrichment for canonical Creator/Model identities (pure-Rust backed)."""

from __future__ import annotations

import os
import threading
import time
from collections.abc import Callable, Mapping, Sequence
from typing import Any

from lib.error_envelope import _rust_bridge as _bridge
from lib.log import get_logger
from lib.runtime.runtime_paths import data_root

logger = get_logger(__name__)

OPENROUTER_MODELS_URL = "https://openrouter.ai/api/v1/models"
OPENROUTER_SOURCE_LABEL = "OpenRouter"
OPENROUTER_SOURCE_URL = "https://openrouter.ai/"
_TTL_ENV = "TOFU_OPENROUTER_CACHE_TTL_SECONDS"
_DEFAULT_TTL_SECONDS = 24 * 60 * 60
_FETCH_TIMEOUT_SECONDS = 12.0
_BACKGROUND_MIN_INTERVAL_SECONDS = 60.0
_MAX_DATASET_ROWS = 2048
_DRIFT_TOLERANCE = 0.25

_lock = threading.Lock()
_memo: dict[str, Any] | None = None
_background: dict[str, Any] = {"running": False, "last_attempt": 0.0, "thread": None}


def _cache_path() -> str:
    return os.path.join(data_root(), "openrouter", "models.json")


def _ttl_seconds() -> int:
    try:
        return max(60, int(os.environ.get(_TTL_ENV, "") or _DEFAULT_TTL_SECONDS))
    except ValueError:
        return _DEFAULT_TTL_SECONDS


def _parse_dataset(payload: Any) -> list[dict[str, Any]]:
    return list(_bridge.call("mc_or_parse_dataset", {"payload": payload}, sanitize=True))


def _fetch_dataset(fetcher: Callable[..., Any] | None = None) -> list[dict[str, Any]]:
    if fetcher is None:
        from lib.http_transport.client import http_get
        fetcher = http_get
    response = fetcher(OPENROUTER_MODELS_URL, timeout=_FETCH_TIMEOUT_SECONDS)
    response.raise_for_status()
    return _parse_dataset(response.json())


def _read_disk_cache() -> dict[str, Any] | None:
    return _bridge.call("mc_or_read_disk_cache", {"path": _cache_path()})


def _write_disk_cache(models: list[dict[str, Any]], fetched_at: float) -> None:
    try:
        _bridge.call("mc_or_write_disk_cache", {"path": _cache_path(), "models": models, "fetched_at": fetched_at}, sanitize=True)
    except OSError as exc:
        logger.debug("[ModelIntelligence] OpenRouter cache write failed: %s", exc)


def _background_refresh(fetcher: Callable[..., Any] | None) -> None:
    global _memo
    try:
        try:
            models = _fetch_dataset(fetcher)
        except Exception as exc:
            logger.warning("[ModelIntelligence] OpenRouter background refresh failed: %s", exc)
            return
        fetched_at = time.time()
        with _lock:
            _memo = {"fetched_at": fetched_at, "models": models}
        _write_disk_cache(models, fetched_at)
    finally:
        with _lock:
            _background["running"] = False


def _schedule_background_refresh(now: float, fetcher: Callable[..., Any] | None) -> None:
    if _background["running"] or now - float(_background["last_attempt"]) < _BACKGROUND_MIN_INTERVAL_SECONDS:
        return
    _background["running"] = True
    _background["last_attempt"] = now
    worker = threading.Thread(target=_background_refresh, args=(fetcher,), name="openrouter-pricing-refresh", daemon=True)
    _background["thread"] = worker
    worker.start()


def _dataset(
    *, force: bool = False, allow_fetch: bool = True,
    fetcher: Callable[..., Any] | None = None, now: float | None = None,
) -> dict[str, Any]:
    global _memo
    current_time = time.time() if now is None else now
    with _lock:
        plan = _bridge.call(
            "mc_or_plan_dataset",
            {"memo": _memo, "disk": _read_disk_cache(), "now": current_time,
             "ttl_seconds": _ttl_seconds(), "force": force, "allow_fetch": allow_fetch},
            sanitize=True,
        )
        if plan["action"] == "ok":
            _memo = plan["freshest"]
            return dict(plan["response"])
        if plan["action"] == "background":
            _schedule_background_refresh(current_time, fetcher)
            return dict(plan["response"])
        freshest = plan["freshest"]
    try:
        models = _fetch_dataset(fetcher)
    except Exception as exc:
        logger.warning("[ModelIntelligence] OpenRouter refresh failed: %s", exc)
        return {"status": "stale", **freshest} if freshest else {"status": "unavailable", "fetched_at": None, "models": []}
    result = {"fetched_at": current_time, "models": models}
    with _lock:
        _memo = result
    _write_disk_cache(models, current_time)
    return {"status": "ok", **result}


def _official_coverage(models: Sequence[Mapping[str, Any]], official_lookup: Callable[[str], Any]) -> list[str]:
    covered: set[str] = set()
    for model in models:
        creator, model_id = str(model.get("creator_id") or ""), str(model.get("model_id") or "")
        if not creator or creator in covered or not model_id:
            continue
        try:
            if official_lookup(model_id.rsplit("/", 1)[-1]) is not None:
                covered.add(creator)
        except Exception as exc:
            logger.debug("official coverage lookup failed for %s: %s", model_id, type(exc).__name__)
    return sorted(covered)


def _block(models: Sequence[Mapping[str, Any]], dataset: Mapping[str, Any], *, official_lookup: Callable[[str], Any]) -> dict[str, Any]:
    return dict(_bridge.call(
        "mc_or_build_block",
        {"models": [dict(m) for m in models], "dataset": dict(dataset), "covered_creators": _official_coverage(models, official_lookup)},
        sanitize=True,
    ))


def _default_official_lookup() -> Callable[[str], Any]:
    from lib.pricing import pricing_for_model
    return pricing_for_model


def _project(models: Sequence[Mapping[str, Any]], *, official_lookup: Callable[[str], Any] | None, fetcher: Callable[..., Any] | None, force: bool) -> dict[str, Any]:
    lookup = official_lookup or _default_official_lookup()
    try:
        return _block(models, _dataset(force=force, allow_fetch=force, fetcher=fetcher), official_lookup=lookup)
    except Exception as exc:
        logger.warning("[ModelIntelligence] OpenRouter %s failed: %s", "forced projection" if force else "pricing projection", exc)
        return _block(models, {"status": "unavailable", "fetched_at": None, "models": []}, official_lookup=lookup)


def pricing_block_for_models(models: Sequence[Mapping[str, Any]], *, official_lookup: Callable[[str], Any] | None = None, fetcher: Callable[..., Any] | None = None) -> dict[str, Any]:
    return _project(models, official_lookup=official_lookup, fetcher=fetcher, force=False)


def refresh_pricing_block(models: Sequence[Mapping[str, Any]], *, official_lookup: Callable[[str], Any] | None = None, fetcher: Callable[..., Any] | None = None) -> dict[str, Any]:
    return _project(models, official_lookup=official_lookup, fetcher=fetcher, force=True)


def fill_document_list_pricing(document: dict[str, Any], fillable: Mapping[str, Any]) -> list[str]:
    models = document.get("models") or []
    res = _bridge.call("mc_or_fill_document_list_pricing", {"models": models, "fillable": dict(fillable)}, sanitize=True)
    applied: list[str] = []
    for u in res.get("updates") or []:
        models[u["index"]]["list_pricing"] = u["list_pricing"]
        applied.append(u["key"])
    return applied


__all__ = ["OPENROUTER_MODELS_URL", "fill_document_list_pricing", "pricing_block_for_models", "refresh_pricing_block"]
