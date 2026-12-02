"""Artificial Analysis enrichment for canonical Creator/Model identities (pure-Rust backed)."""

from __future__ import annotations

import os
import threading
import time
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from types import MappingProxyType
from typing import Any

from lib.error_envelope import _rust_bridge as _bridge
from lib.log import get_logger
from lib.runtime.runtime_paths import data_root

from ._score_matching import normalize_name

logger = get_logger(__name__)

AA_API_URL = "https://artificialanalysis.ai/api/v2/language/models/free"
AA_SOURCE_LABEL = "Artificial Analysis"
AA_SOURCE_URL = "https://artificialanalysis.ai/"
_TTL_ENV = "TOFU_AA_CACHE_TTL_SECONDS"
_DEFAULT_TTL_SECONDS = 24 * 60 * 60
_CACHE_SCHEMA = 2
_FETCH_TIMEOUT_SECONDS = 8.0
_BACKGROUND_MIN_INTERVAL_SECONDS = 60.0
_MAX_DATASET_ROWS = 4096
_MAX_DATASET_PAGES = 24

_lock = threading.Lock()
_memo: dict[str, Any] | None = None
_background: dict[str, Any] = {"running": False, "last_attempt": 0.0, "thread": None}
_disk_memo: tuple[tuple[int, int, int], dict[str, Any]] | None = None
_routing_memo: tuple[list[dict[str, Any]], RoutingSpeedIndex] | None = None


def _cache_path() -> str:
    return os.path.join(data_root(), "aa_index", "models.json")


def _ttl_seconds() -> int:
    try:
        return max(60, int(os.environ.get(_TTL_ENV, "") or _DEFAULT_TTL_SECONDS))
    except ValueError:
        return _DEFAULT_TTL_SECONDS


def _parse_dataset(payload: Any) -> list[dict[str, Any]]:
    return list(_bridge.call("mc_aa_parse_dataset", {"payload": payload}, sanitize=True))


def _fetch_dataset(api_key: str, fetcher: Callable[..., Any] | None = None) -> dict[str, Any]:
    if not api_key:
        raise PermissionError("Artificial Analysis API key is not configured")
    if fetcher is None:
        from lib.http_transport.client import http_get
        fetcher = http_get
    models: list[dict[str, Any]] = []
    index_version: int | float | None = None
    page = 1
    while page <= _MAX_DATASET_PAGES and len(models) < _MAX_DATASET_ROWS:
        url = AA_API_URL if page == 1 else f"{AA_API_URL}?page={page}"
        response = fetcher(url, timeout=_FETCH_TIMEOUT_SECONDS, headers={"x-api-key": api_key})
        response.raise_for_status()
        parsed = _bridge.call("mc_aa_parse_page", {"payload": response.json(), "page": page}, sanitize=True)
        models.extend(parsed["models"])
        if index_version is None:
            index_version = parsed["index_version"]
        if not parsed["next_page"]:
            break
        page = int(parsed["next_page"])
    return {"models": models[:_MAX_DATASET_ROWS], "index_version": index_version}


def _read_disk_cache() -> dict[str, Any] | None:
    return _bridge.call("mc_aa_read_disk_cache", {"path": _cache_path()})


def _read_disk_cache_memoized() -> dict[str, Any] | None:
    global _disk_memo
    try:
        st = os.stat(_cache_path())
    except OSError:
        return None
    identity = (st.st_ino, st.st_mtime_ns, st.st_size)
    if _disk_memo is not None and _disk_memo[0] == identity:
        return _disk_memo[1]
    dataset = _read_disk_cache()
    _disk_memo = (identity, dataset) if dataset is not None else None
    return dataset


def _write_disk_cache(dataset: Mapping[str, Any]) -> None:
    try:
        _bridge.call("mc_aa_write_disk_cache", {"path": _cache_path(), "dataset": dict(dataset)}, sanitize=True)
    except OSError as exc:
        logger.debug("[ModelIntelligence] AA cache write failed: %s", exc)


def _background_refresh(api_key: str, fetcher: Callable[..., Any] | None) -> None:
    global _memo
    try:
        try:
            fetched = _fetch_dataset(api_key, fetcher)
        except Exception as exc:
            logger.warning("[ModelIntelligence] AA background refresh failed: %s", exc)
            return
        dataset = {"schema": _CACHE_SCHEMA, "fetched_at": time.time(), **fetched}
        with _lock:
            _memo = dataset
        _write_disk_cache(dataset)
    finally:
        with _lock:
            _background["running"] = False


def _schedule_background_refresh(api_key: str, now: float, fetcher: Callable[..., Any] | None) -> None:
    if _background["running"] or now - float(_background["last_attempt"]) < _BACKGROUND_MIN_INTERVAL_SECONDS:
        return
    _background["running"] = True
    _background["last_attempt"] = now
    worker = threading.Thread(target=_background_refresh, args=(api_key, fetcher), name="aa-index-refresh", daemon=True)
    _background["thread"] = worker
    worker.start()


def _fetched_at(dataset: Mapping[str, Any]) -> float | None:
    try:
        return float(dataset.get("fetched_at") or 0)
    except (TypeError, ValueError, OverflowError):
        return None


def _is_current(dataset: Mapping[str, Any], now: float) -> bool:
    fetched_at = _fetched_at(dataset)
    return dataset.get("schema") == _CACHE_SCHEMA and fetched_at is not None and 0 <= now - fetched_at < _ttl_seconds()


def _dataset(
    api_key: str, *, force: bool = False, allow_fetch: bool = True,
    fetcher: Callable[..., Any] | None = None, now: float | None = None,
) -> dict[str, Any]:
    global _memo
    if not api_key:
        return {"status": "no_key", "fetched_at": None, "models": []}
    current_time = time.time() if now is None else now
    with _lock:
        plan = _bridge.call(
            "mc_aa_plan_dataset",
            {"memo": _memo, "disk": _read_disk_cache(), "now": current_time,
             "ttl_seconds": _ttl_seconds(), "force": force, "allow_fetch": allow_fetch},
            sanitize=True,
        )
        if plan["action"] == "ok":
            _memo = plan["freshest"]
            return dict(plan["response"])
        if plan["action"] == "background":
            _schedule_background_refresh(api_key, current_time, fetcher)
            return dict(plan["response"])
        freshest = plan["freshest"]
    try:
        fetched = _fetch_dataset(api_key, fetcher)
    except Exception as exc:
        logger.warning("[ModelIntelligence] AA refresh failed: %s", exc)
        return {"status": "stale", **freshest} if freshest else {"status": "unavailable", "fetched_at": None, "models": []}
    result = {"schema": _CACHE_SCHEMA, "fetched_at": current_time, **fetched}
    with _lock:
        _memo = result
    _write_disk_cache(result)
    return {"status": "ok", **result}


def refresh_when_stale(api_key: str) -> str:
    try:
        return str(_dataset(api_key, allow_fetch=False).get("status") or "unavailable")
    except Exception as exc:
        logger.warning("[ModelIntelligence] AA refresh scheduling failed: %s", exc)
        return "unavailable"


def _block(models: Sequence[Mapping[str, Any]], dataset: Mapping[str, Any], *, key_source: str | None, key_hint: str) -> dict[str, Any]:
    return dict(_bridge.call(
        "mc_aa_build_block",
        {"models": [dict(m) for m in models], "dataset": dict(dataset), "key_source": key_source, "key_hint": key_hint},
        sanitize=True,
    ))


def _project(models: Sequence[Mapping[str, Any]], *, api_key: str, key_source: str | None, key_hint: str, force: bool) -> dict[str, Any]:
    try:
        return _block(models, _dataset(api_key, force=force, allow_fetch=force), key_source=key_source, key_hint=key_hint)
    except Exception as exc:
        logger.warning("[ModelIntelligence] AA %s failed: %s", "forced projection" if force else "projection", exc)
        return _block(models, {"status": "unavailable", "fetched_at": None, "models": []}, key_source=key_source, key_hint=key_hint)


def aa_block_for_models(models: Sequence[Mapping[str, Any]], *, api_key: str, key_source: str | None, key_hint: str = "") -> dict[str, Any]:
    return _project(models, api_key=api_key, key_source=key_source, key_hint=key_hint, force=False)


def refresh_scores(models: Sequence[Mapping[str, Any]], *, api_key: str, key_source: str | None, key_hint: str = "") -> dict[str, Any]:
    return _project(models, api_key=api_key, key_source=key_source, key_hint=key_hint, force=True)


def cached_routing_scores(models: Sequence[Mapping[str, Any]]) -> dict[str, Any]:
    with _lock:
        dataset = _memo or _read_disk_cache()
    if not dataset:
        return {}
    return dict(_bridge.call(
        "mc_aa_cached_routing_scores",
        {"models": [dict(m) for m in models], "dataset": dict(dataset), "now": time.time(), "ttl_seconds": _ttl_seconds()},
        sanitize=True,
    ))


@dataclass(frozen=True)
class RoutingSpeed:
    output_tokens_per_second: float
    intelligence: float | None
    fast: bool


class RoutingSpeedIndex:
    __slots__ = ("_entries",)

    def __init__(self, entries: Mapping[str, RoutingSpeed] | None = None) -> None:
        self._entries = MappingProxyType(dict(entries or {}))

    def __bool__(self) -> bool:
        return bool(self._entries)

    def evidence(self, model_id: Any) -> RoutingSpeed | None:
        return self._entries.get(normalize_name(model_id))


_EMPTY_ROUTING_INDEX = RoutingSpeedIndex()


def _build_routing_index(rows: Sequence[Mapping[str, Any]]) -> RoutingSpeedIndex:
    raw = _bridge.call("mc_aa_build_routing_index", {"rows": list(rows)}, sanitize=True)
    return RoutingSpeedIndex({
        k: RoutingSpeed(float(v["output_tokens_per_second"]), v["intelligence"], bool(v["fast"]))
        for k, v in raw.items()
    })


def routing_speed_index() -> RoutingSpeedIndex:
    global _routing_memo
    with _lock:
        candidates = [row for row in (_memo, _read_disk_cache_memoized()) if row]
    dataset = max(candidates, key=lambda row: _fetched_at(row) or 0.0, default=None)
    if dataset is None or not _is_current(dataset, time.time()):
        return _EMPTY_ROUTING_INDEX
    rows = dataset.get("models") or []
    with _lock:
        memo = _routing_memo
    if memo is not None and memo[0] is rows:
        return memo[1]
    index = _build_routing_index(rows)
    with _lock:
        _routing_memo = (rows, index)
    return index


__all__ = [
    "AA_API_URL", "RoutingSpeed", "RoutingSpeedIndex", "aa_block_for_models",
    "cached_routing_scores", "refresh_scores", "refresh_when_stale", "routing_speed_index",
]
