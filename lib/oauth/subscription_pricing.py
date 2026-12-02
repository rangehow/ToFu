"""List prices a subscription vendor publishes — pure-Rust authority via `packages/tofu-oauth`."""
from __future__ import annotations

from dataclasses import dataclass

from lib.oauth._rust_bridge import call as _rust_call

PERIOD_MONTH, UNIT_PLAN, UNIT_MEMBER = 'month', 'plan', 'member'
MISSING_NOT_PUBLISHED = 'not_published'
MISSING_TIER_UNKNOWN = 'tier_unknown'
MISSING_TIER_CLEARED = 'tier_cleared'
MISSING_TIER_SELECTION_INVALID = 'tier_selection_invalid'
MISSING_EXCHANGE_RATE = 'exchange_rate_unavailable'
MISSING_ACCOUNT = 'account_not_connected'


@dataclass(frozen=True, slots=True)
class PlanTier:
    name: str
    amount: float
    currency: str
    unit: str
    source_url: str
    checked_at: str
    note: str = ''


SUBSCRIPTION_PRICES: dict[str, tuple[PlanTier, ...]] = {
    provider: tuple(
        PlanTier(name=str(r['name']), amount=float(r['amount']), currency=str(r['currency']),
                 unit=str(r['unit']), source_url=str(r['source_url']), checked_at=str(r['checked_at']),
                 note=str(r.get('note') or ''))
        for r in rows
    )
    for provider, rows in _rust_call('subscription_prices_catalog').items()
}


def _exchange_rate() -> dict:
    from lib.pricing import get_pricing_data
    try:
        data = get_pricing_data()
    except Exception:
        return {'usdToCny': None, 'source': 'unavailable', 'updatedAt': 0}
    return dict(_rust_call('extract_exchange_rate', {'pricing_data': data}, sanitize=True))


def subscription_price(provider: str, rate: float | None, selected_tier: str | None = None, *, cleared: bool = False) -> dict:
    return dict(_rust_call('subscription_price', {
        'provider': str(provider or ''), 'rate': rate, 'selected_tier': selected_tier, 'cleared': bool(cleared),
    }, sanitize=True))


def build_subscription_pricing(subscriptions, selections=None, detected=None) -> dict:
    return dict(_rust_call('build_subscription_pricing', {
        'subscriptions': list(subscriptions or ()), 'exchange': _exchange_rate(),
        'selections': selections if isinstance(selections, dict) else {},
        'detected': detected if isinstance(detected, dict) else {},
    }, sanitize=True))


__all__ = [
    'MISSING_ACCOUNT', 'MISSING_EXCHANGE_RATE', 'MISSING_NOT_PUBLISHED', 'MISSING_TIER_CLEARED',
    'MISSING_TIER_SELECTION_INVALID', 'MISSING_TIER_UNKNOWN', 'PERIOD_MONTH', 'SUBSCRIPTION_PRICES',
    'PlanTier', 'build_subscription_pricing', 'subscription_price',
]
