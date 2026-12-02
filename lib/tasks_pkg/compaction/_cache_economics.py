"""Shared cache rewrite/payback policy for optional L1 and L2 candidates (Rust-backed)."""

from __future__ import annotations

from collections.abc import Mapping

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._constants import _AUTO_COMPACT_MIN_PAYBACK_ROUNDS
from lib.tasks_pkg.compaction._tokens import _observed_compaction_cadence_payback_horizon

logger = get_logger(__name__)

_UNSET = object()


def _task_econ_view(task: Mapping | None) -> dict:
    if not isinstance(task, Mapping):
        return {}
    out: dict = {}
    for k in ("id", "model", "provider_id", "_compactionCacheObservation"):
        if k in task:
            out[k] = task[k]
    cfg = task.get("config")
    if isinstance(cfg, Mapping):
        out["config"] = {
            ck: cfg[ck]
            for ck in ("model", "provider_id", "providerId")
            if ck in cfg
        }
    return out


def _main_route(task: Mapping) -> tuple[str, str | None]:
    res = _rust_bridge.call(
        "cache_econ_main_route",
        {"task": _task_econ_view(task)},
    )
    return res["model"], res["provider_id"]


def _main_route_rates(model, provider_id, *, prompt_tokens: int, exchange_rate):
    """Return ``(pricing, verified rates)`` or raise for unverified evidence."""
    from lib.tasks_pkg.compaction._summary_cost import (
        _lookup_verified_pricing,
        _verified_rates,
    )

    pricing = _lookup_verified_pricing(model, provider_id, prompt_tokens=prompt_tokens)
    return pricing, _verified_rates(pricing, usd_to_cny=exchange_rate)


def main_route_pricing_verified(task: dict | None, *, prompt_tokens: int) -> bool:
    """Whether the current prompt has verified main-route rates."""
    from lib.pricing import get_pricing_data

    model, provider_id = _main_route(task if isinstance(task, Mapping) else {})
    try:
        _main_route_rates(
            model,
            provider_id,
            prompt_tokens=max(0, int(prompt_tokens)),
            exchange_rate=get_pricing_data().get("usdToCny"),
        )
    except Exception as exc:
        logger.debug("[Compact] main-route pricing unverified: %s", exc)
        return False
    return True


def sent_step_rewrite_economics(
    task: dict | None, *, tokens_before: int, tokens_after: int, prompt_tokens: int
) -> dict:
    """Price an edit of the previous request's last tool step for the next request."""
    from lib.pricing import get_pricing_data

    model, provider_id = _main_route(task if isinstance(task, Mapping) else {})
    rates = None
    try:
        _, rates = _main_route_rates(
            model,
            provider_id,
            prompt_tokens=max(0, int(prompt_tokens)),
            exchange_rate=get_pricing_data().get("usdToCny"),
        )
    except Exception as exc:
        logger.debug("[Compact] sent-step rewrite pricing unverified: %s", exc)
    return _rust_bridge.call(
        "cache_econ_sent_step",
        {
            "tokens_before": max(0, int(tokens_before)),
            "tokens_after": max(0, int(tokens_after)),
            "rates": rates,
        },
    )


def _proactive_cache_economics(
    task: dict | None,
    *,
    tokens_before: int,
    candidate_tokens: int,
    summary_usage_tokens: int = 0,
    summary_usage=_UNSET,
    summary_cost=_UNSET,
    rewrite_from_tokens: int = 0,
) -> dict:
    """Project all-in API-equivalent break-even, not token-percent savings."""
    from lib.pricing import get_pricing_data
    from lib.tasks_pkg.compaction._cache_evidence import (
        current_cache_read,
        current_route_cache_cold,
        current_warm_prefix_tokens,
    )
    from lib.tasks_pkg.compaction._summary_cost import summary_cost_details

    task_map = dict(task) if isinstance(task, Mapping) else {}
    model, provider_id = _main_route(task_map)
    if summary_usage is not _UNSET:
        actual_summary_cost = summary_cost_details(summary_usage)
    elif summary_cost is not _UNSET:
        actual_summary_cost = summary_cost
    elif summary_usage_tokens:
        actual_summary_cost = {"costUsd": None, "reason": "usage_unavailable"}
    else:
        actual_summary_cost = {"costUsd": 0.0, "known": True}

    cache_read = current_cache_read(task_map)
    warm_prefix = current_warm_prefix_tokens(task_map)
    route_cold = current_route_cache_cold(task_map)

    total_before = max(0, int(tokens_before))
    total_after = max(0, int(candidate_tokens))
    before_pricing = before_rates = after_pricing = after_rates = None
    try:
        exchange_rate = get_pricing_data().get("usdToCny")
        before_pricing, before_rates = _main_route_rates(
            model, provider_id, prompt_tokens=total_before, exchange_rate=exchange_rate
        )
        after_pricing, after_rates = _main_route_rates(
            model, provider_id, prompt_tokens=total_after, exchange_rate=exchange_rate
        )
    except Exception as exc:
        logger.debug("[Compact] cache pricing lookup failed: %s", exc)
        before_pricing = before_rates = after_pricing = after_rates = None

    res = _rust_bridge.call(
        "cache_econ_proactive",
        {
            "task": _task_econ_view(task_map),
            "tokens_before": total_before,
            "candidate_tokens": total_after,
            "rewrite_from_tokens": int(rewrite_from_tokens or 0),
            "actual_summary_cost": (
                dict(actual_summary_cost) if isinstance(actual_summary_cost, Mapping) else {}
            ),
            "before_pricing": before_pricing,
            "before_rates": before_rates,
            "after_pricing": after_pricing,
            "after_rates": after_rates,
            "cache_read": int(cache_read),
            "warm_prefix": int(warm_prefix),
            "route_cold": bool(route_cold),
        },
    )
    if res.pop("payback_rounds_infinite", False) or res.get("payback_rounds") is None:
        res["payback_rounds"] = float("inf")
    return res


def _proactive_payback_policy(
    task: dict | None,
    *,
    current_round: object = None,
    remaining_api_rounds: object = None,
) -> tuple[float, str]:
    """One measured-cadence ROI policy, independent of legacy strategy names."""
    minimum = max(0.0, float(_AUTO_COMPACT_MIN_PAYBACK_ROUNDS))
    horizon = _observed_compaction_cadence_payback_horizon(
        task, current_round, remaining_api_rounds=remaining_api_rounds
    )
    res = _rust_bridge.call(
        "cache_econ_payback_policy",
        {"min_payback_rounds": minimum, "horizon": float(horizon)},
    )
    return float(res["horizon"]), str(res["policy"])
