"""List prices a subscription vendor publishes for its own plan.

Single-path pure-Rust authority via ``packages/tofu-oauth``.
"""

from __future__ import annotations

from dataclasses import dataclass

from lib.oauth._rust_bridge import call as _rust_call

PERIOD_MONTH = 'month'
UNIT_PLAN = 'plan'
UNIT_MEMBER = 'member'


@dataclass(frozen=True, slots=True)
class PlanTier:
    """One vendor-published monthly price for a plan tier."""

    name: str
    amount: float
    currency: str
    unit: str
    source_url: str
    checked_at: str
    note: str = ''


def _load_subscription_prices() -> dict[str, tuple[PlanTier, ...]]:
    raw = _rust_call('subscription_prices_catalog')
    return {
        provider: tuple(
            PlanTier(
                name=str(row['name']),
                amount=float(row['amount']),
                currency=str(row['currency']),
                unit=str(row['unit']),
                source_url=str(row['source_url']),
                checked_at=str(row['checked_at']),
                note=str(row.get('note') or ''),
            )
            for row in rows
        )
        for provider, rows in raw.items()
    }


SUBSCRIPTION_PRICES: dict[str, tuple[PlanTier, ...]] = _load_subscription_prices()

MISSING_NOT_PUBLISHED = 'not_published'
MISSING_TIER_UNKNOWN = 'tier_unknown'
MISSING_TIER_CLEARED = 'tier_cleared'
MISSING_TIER_SELECTION_INVALID = 'tier_selection_invalid'
MISSING_EXCHANGE_RATE = 'exchange_rate_unavailable'
MISSING_ACCOUNT = 'account_not_connected'


def _exchange_rate() -> dict:
    """The shared USD→CNY display rate, with its source and capture time."""
    from lib.pricing import get_pricing_data

    try:
        data = get_pricing_data()
    except Exception:
        return {'usdToCny': None, 'source': 'unavailable', 'updatedAt': 0}
    return dict(_rust_call('extract_exchange_rate', {'pricing_data': data}, sanitize=True))


def subscription_price(provider: str, rate: float | None,
                       selected_tier: str | None = None, *,
                       cleared: bool = False) -> dict:
    """One provider's entitlement price state; never guesses a tier."""
    return dict(_rust_call('subscription_price', {
        'provider': str(provider or ''),
        'rate': rate,
        'selected_tier': selected_tier,
        'cleared': bool(cleared),
    }, sanitize=True))


def build_subscription_pricing(subscriptions, selections=None, detected=None) -> dict:
    """Project every directory subscription's price state."""
    exchange = _exchange_rate()
    return dict(_rust_call('build_subscription_pricing', {
        'subscriptions': list(subscriptions or ()),
        'exchange': exchange,
        'selections': selections if isinstance(selections, dict) else {},
        'detected': detected if isinstance(detected, dict) else {},
    }, sanitize=True))


__all__ = [
    'MISSING_ACCOUNT',
    'MISSING_EXCHANGE_RATE',
    'MISSING_NOT_PUBLISHED',
    'MISSING_TIER_CLEARED',
    'MISSING_TIER_SELECTION_INVALID',
    'MISSING_TIER_UNKNOWN',
    'PERIOD_MONTH',
    'SUBSCRIPTION_PRICES',
    'PlanTier',
    'build_subscription_pricing',
    'subscription_price',
]
