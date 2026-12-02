"""lib/llm_dispatch/config/_pricing.py — Pricing-tier tables & resolution (Rust-backed)."""

from __future__ import annotations

from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import get_logger
from lib.model_info.capability_taxonomy import (
    DISPATCHER_NON_CHAT_CAPS as _NON_CHAT_CAPS,
)

logger = get_logger(__name__)

PRICING_TIERS: list[tuple[str, float, float]] = [
    (str(tag), float(in_max), float(out_max))
    for tag, in_max, out_max in _bridge.call('config_pricing_tiers')
]

MANAGED_TIER_TAGS: frozenset[str] = frozenset(tag for tag, *_ in PRICING_TIERS)


def _usd_cny_rate() -> float:
    try:
        from lib.pricing import DEFAULT_USD_CNY_RATE
        return float(DEFAULT_USD_CNY_RATE)
    except Exception:
        return 7.24


def _resolve_prices(model_id: str,
                    input_price: float | None = None,
                    output_price: float | None = None) -> tuple[float | None, float | None]:
    inp, out = input_price, output_price
    if inp is None or out is None:
        try:
            from lib.pricing import pricing_for_model
        except Exception as e:
            logger.debug('[PricingTiers] MODEL_PRICING unavailable: %s', e)
            return inp, out
        pricing = pricing_for_model(model_id)
        if pricing:
            if inp is None:
                inp = pricing.get('input')
            if out is None:
                out = pricing.get('output')
    return inp, out


def _tier_matches(tier: tuple[str, float, float],
                  inp: float | None,
                  out: float | None,
                  fallback_cost_per_1k: float | None) -> bool:
    _tag, in_max, out_max = tier
    return bool(_bridge.call('config_tier_matches', {
        'in_max': float(in_max),
        'out_max': float(out_max),
        'input_price': inp,
        'output_price': out,
        'fallback_cost_per_1k': fallback_cost_per_1k,
    }))


def get_pricing_tiers(model_id: str,
                      fallback_cost_per_1k: float | None = None,
                      input_price: float | None = None,
                      output_price: float | None = None) -> set[str]:
    inp, out = _resolve_prices(model_id, input_price, output_price)
    return set(_bridge.call('config_compute_pricing_tiers', {
        'input_price': inp,
        'output_price': out,
        'fallback_cost_per_1k': fallback_cost_per_1k,
    }))


def _row_price_usd(m: dict, top_key: str, nested_key: str):
    return _bridge.call('config_row_price_usd', {
        'row': m,
        'top_key': top_key,
        'nested_key': nested_key,
        'usd_cny_rate': _usd_cny_rate(),
    })


def _model_input_price(m: dict):
    return _row_price_usd(m, 'input_price', 'input')


def _model_output_price(m: dict):
    return _row_price_usd(m, 'output_price', 'output')


def reevaluate_pricing_tags(models: list[dict], *, log_prefix: str = '',
                            strip_unpriced: bool = True) -> dict:
    """Re-evaluate all managed pricing-tier tags on *models* in place via Rust."""
    catalog_prices: dict[str, dict[str, float | None]] = {}
    try:
        from lib.pricing import pricing_for_model
    except Exception as e:
        logger.debug('[PricingTiers] MODEL_PRICING unavailable: %s', e)
        pricing_for_model = None
    if pricing_for_model is not None:
        for m in models:
            mid = m.get('model_id', '')
            if mid and mid not in catalog_prices:
                p = pricing_for_model(mid)
                if p:
                    catalog_prices[mid] = {
                        'input': p.get('input'),
                        'output': p.get('output'),
                    }

    res = _bridge.call('config_reevaluate_pricing_tags', {
        'models': models,
        'catalog_prices': catalog_prices,
        'strip_unpriced': bool(strip_unpriced),
        'usd_cny_rate': _usd_cny_rate(),
        'non_chat_caps': sorted(_NON_CHAT_CAPS),
    })
    updated_models = res.get('models') or []
    for orig, upd in zip(models, updated_models):
        if 'capabilities' in upd:
            orig['capabilities'] = upd['capabilities']
    summary = res.get('summary') or {}
    changed = int(summary.get('changed') or 0)
    if changed:
        added = summary.get('added') or {}
        removed = summary.get('removed') or {}
        parts = []
        for tag in sorted(MANAGED_TIER_TAGS):
            a, r = added.get(tag, 0), removed.get(tag, 0)
            if a or r:
                parts.append('%s +%d/-%d' % (tag, a, r))
        prefix = ('%s ' % log_prefix) if log_prefix else ''
        logger.info('[PricingTags] %sre-evaluated %d/%d models: %s',
                    prefix, changed, len(models), ', '.join(parts) or 'no net change')
    return summary
