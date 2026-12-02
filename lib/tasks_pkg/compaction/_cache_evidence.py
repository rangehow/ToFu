"""Current-attempt cache evidence for economic decisions (Rust-backed)."""

from __future__ import annotations

from lib.tasks_pkg.compaction import _rust_bridge

COLD_ROUTE_READBACK_FAILURES = 2
_READBACK_SUCCESS_SHARE = 0.5
_READBACK_EVIDENCE_FLOOR_TOKENS = 4096
_TASK_CACHE_KEYS = ("id", "model", "provider_id", "config", "_compactionCacheObservation")


def _task_cache_view(task):
    if not isinstance(task, dict):
        return None
    out = {}
    for k in _TASK_CACHE_KEYS:
        if k in task:
            v = task[k]
            if k == "config" and isinstance(v, dict):
                out[k] = {
                    ck: v[ck]
                    for ck in ("model", "provider_id", "providerId")
                    if ck in v
                }
            else:
                out[k] = v
    return out


def current_cache_read(task):
    return int(_rust_bridge.call("cache_evidence_current_read", {"task": _task_cache_view(task)}))


def current_route_cache_cold(task):
    """True once this task's current route failed consecutive readbacks."""
    return bool(_rust_bridge.call("cache_evidence_route_cold", {"task": _task_cache_view(task)}))


def current_warm_prefix_tokens(task):
    """Tokens the next request on this route can read back from the cache."""
    return int(_rust_bridge.call("cache_evidence_warm_prefix", {"task": _task_cache_view(task)}))


def next_cache_observation(
    previous, *, task_id, model, provider_id, cache_read, cache_write
):
    """Return the observation for one completed round on one route."""
    return _rust_bridge.call(
        "cache_evidence_next_observation",
        {
            "previous": previous if isinstance(previous, dict) else None,
            "task_id": task_id,
            "model": model,
            "provider_id": provider_id,
            "cache_read": cache_read,
            "cache_write": cache_write,
        },
    )
