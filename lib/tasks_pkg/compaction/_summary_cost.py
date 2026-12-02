"""Summary-call price evidence and bounded receipt aggregation (Rust-backed)."""

from __future__ import annotations

from collections.abc import Mapping
import math

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge

logger = get_logger(__name__)

_COST_BASIS = "metered_api_equivalent"
_ESTIMATED_SOURCES = {"default_estimate", "qwen_default_estimate"}
_COMPONENTS = ("inputCostUsd", "outputCostUsd", "cacheWriteCostUsd", "cacheReadCostUsd")


def _nonnegative_finite(value):
    if isinstance(value, bool) or value is None:
        return None
    try:
        number = float(value)
    except (TypeError, ValueError, OverflowError):
        return None
    return number if math.isfinite(number) and number >= 0 else None


def _unknown(reason):
    return {"costUsd": None, "known": False, "reason": reason, "costBasis": _COST_BASIS}


def _verified_rates(pricing, *, usd_to_cny=None):
    """Validate resolver evidence; share currency/rate checks with payback."""
    if not isinstance(pricing, Mapping) or not pricing:
        raise ValueError("pricing_unavailable")
    return _rust_bridge.call("summary_cost_verified_rates", {"pricing": dict(pricing), "usd_to_cny": usd_to_cny})


def _lookup_verified_pricing(model, provider_id, *, prompt_tokens):
    """Reject incomplete raw overrides before the display resolver fills zeros."""
    from lib.pricing import lookup_pricing
    from lib.pricing._provider import get_provider_pricing_snapshot
    from lib.pricing._tables import pricing_for_model

    pricing = lookup_pricing(model, provider_id, prompt_tokens=prompt_tokens)
    if not isinstance(pricing, Mapping):
        raise ValueError("pricing_unavailable")
    source = pricing.get("_pricingSource")
    if source == "provider_override":
        raw = get_provider_pricing_snapshot().get(provider_id, {}).get(model)
    elif source == "model_table":
        raw = pricing_for_model(model)
    else:
        raise ValueError("pricing_unavailable")
    if not isinstance(raw, Mapping) or not raw:
        raise ValueError("pricing_unavailable")
    _rust_bridge.call("summary_cost_validate_raw_pricing", {"raw": dict(raw), "prompt_tokens": int(prompt_tokens)})
    return pricing


def _json_safe_usage(val):
    if val is None or isinstance(val, (str, bool)):
        return val
    if isinstance(val, int):
        return val if val.bit_length() <= 63 else "__huge__"
    if isinstance(val, float):
        return val if math.isfinite(val) else "__nonfinite__"
    if isinstance(val, Mapping):
        return {str(k): _json_safe_usage(v) for k, v in val.items() if isinstance(k, str)}
    return "__invalid__"


def _complete_usage(usage):
    """Validate observed counters without duplicating the engine's alias map."""
    from lib.cost import _USAGE_KEY_ALIASES, _USAGE_NESTED_ALIASES, normalize_usage, split_input_tokens

    if not isinstance(usage, Mapping) or not usage:
        return False
    try:
        counts = normalize_usage(usage)
        prompt_tokens = int(split_input_tokens(usage)[1])
        cache_sum = int(counts["cache_read"]) + int(counts["cache_write"])
    except Exception:
        return False
    return bool(_rust_bridge.call("summary_cost_complete_usage", {
        "usage": _json_safe_usage(usage),
        "key_aliases": {k: list(v) for k, v in _USAGE_KEY_ALIASES.items()},
        "nested_aliases": {k: [[p, c] for p, c in v] for k, v in _USAGE_NESTED_ALIASES.items()},
        "split_prompt_tokens": prompt_tokens,
        "cache_sum": cache_sum,
    }))


def price_summary_call(usage, *, model, provider_id=None, declared_pricing=None):
    """Price one actual summary attempt at its own route and full prompt tier."""
    from lib.cost import compute_cost, normalize_usage, split_input_tokens
    from lib.pricing import get_pricing_data

    if not _complete_usage(usage):
        return _unknown("usage_unavailable")
    if not isinstance(model, str) or not model or not isinstance(provider_id, str) or not provider_id:
        return _unknown("route_unavailable")
    raw = dict(usage)
    try:
        prompt_tokens = split_input_tokens(raw)[1]
        if declared_pricing is None:
            pricing = _lookup_verified_pricing(model, provider_id, prompt_tokens=prompt_tokens)
        else:
            from lib.pricing._provider import _choose_context_tier, normalize_pricing
            from lib.tasks_pkg.compaction._summary_routing import _project_cost

            if _project_cost({"providerId": provider_id, "declaredPricing": declared_pricing}, prompt_tokens, 0) is None:
                raise ValueError("offering_pricing_unavailable")
            pricing = normalize_pricing("", declared_pricing)
            selected = _choose_context_tier(pricing.get("contextTiers"), prompt_tokens)
            if selected:
                pricing.update(selected)
                pricing["selectedTier"] = selected
            pricing.update(_rust_bridge.call("summary_cost_declared_cache_muls", {
                "declared_pricing": dict(declared_pricing),
                "resolved_input": float(pricing["input"]),
                "prompt_tokens": int(prompt_tokens),
            }))
            pricing["_pricingSource"] = "admitted_offering_price"
        rates = _verified_rates(pricing, usd_to_cny=get_pricing_data().get("usdToCny"))
        cost = compute_cost(
            raw, model_id=model, provider_id=provider_id,
            **({"pricing_override": pricing} if declared_pricing is not None else {}),
        )
        return dict(_rust_bridge.call("summary_cost_finalize_price", {
            "cost": _json_safe_usage(cost) if isinstance(cost, Mapping) else None,
            "model": model,
            "provider_id": provider_id,
            "rates": rates,
            "is_zero_usage": not any(normalize_usage(raw).values()),
            "prompt_tokens": int(prompt_tokens),
            "selected_tier": pricing.get("selectedTier"),
        }))
    except Exception as diagnostic_error:
        logger.debug("price_summary_call failure handled: %s", type(diagnostic_error).__name__)
        return _unknown("pricing_unavailable")


def _recorded_cost(cost, *, model, provider, usage):
    """Keep call-time evidence; never reprice a failed/unknown historical row."""
    if not isinstance(cost, Mapping):
        return _unknown("invalid_cost")
    from lib.cost import _cache_write_1h_tokens, normalize_usage, split_input_tokens
    try:
        expected_prompt = int(split_input_tokens(usage)[1])
        expected_1h = int(_cache_write_1h_tokens(usage, normalize_usage(usage)["cache_write"]))
    except (TypeError, ValueError):
        return _unknown("invalid_cost")
    return _rust_bridge.call("summary_cost_validate_recorded", {
        "cost": dict(cost),
        "model": model if isinstance(model, str) else "",
        "provider": provider if isinstance(provider, str) else "",
        "expected_prompt_tokens": expected_prompt,
        "expected_1h_tokens": expected_1h,
    })


def summary_cost_details(usage, *, fallback_model="", fallback_provider=None):
    """Sum all attempts, retaining at most 16 route/price rows in a receipt."""
    raw = dict(usage) if isinstance(usage, Mapping) else {}
    extracted = _rust_bridge.call("summary_cost_extract_calls", {
        "usage": raw, "fallback_model": str(fallback_model or ""), "fallback_provider": fallback_provider,
    })
    priced_rows = []
    for row in extracted:
        call_usage, model, provider = row.get("usage"), row.get("model"), row.get("provider_id")
        if not _complete_usage(call_usage):
            cost = _unknown("usage_unavailable")
        elif row.get("hasCost"):
            cost = _recorded_cost(row["cost"], model=model, provider=provider, usage=call_usage)
        else:
            cost = price_summary_call(call_usage, model=model, provider_id=provider)
        priced_rows.append({"model": str(model or ""), "providerId": str(provider or ""), "cost": cost})
    return _rust_bridge.call("summary_cost_aggregate", {"calls": priced_rows})
