"""List prices a subscription vendor publishes for its own plan.

The provider template that connects a plan is not a price source: one template
can serve several tiers (OpenCode Go / Go Plus / Go Teams, Tencent Lite / Pro),
and the owner's purchased tier is not part of the credential.  A plan whose
tier is ambiguous therefore stays ``unknown`` instead of borrowing a tier's
price.  Only an unambiguous, officially published price becomes ``known``.

Amounts keep the vendor's currency.  A CNY price is converted to USD with the
already-running display exchange-rate authority (``lib.pricing``), and that
rate travels with the projection so the Settings comparison can name it.  A
missing rate is an explicit ``exchange_rate_unavailable``, never an invented
conversion.

This module contains data and pure projection only: no network, storage or
credential access.
"""

from __future__ import annotations

import math
from dataclasses import dataclass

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


#: Vendor pages read on the stated date.  A provider absent here either does
#: not publish a list price for this plan or publishes several tiers without a
#: credential-visible tier selector; both remain unknown.
SUBSCRIPTION_PRICES: dict[str, tuple[PlanTier, ...]] = {
    'bailian_coding_plan': (
        PlanTier('Pro', 200.0, 'CNY', UNIT_PLAN,
                 'https://help.aliyun.com/zh/model-studio/coding-plan',
                 '2026-11-25',
                 'The only purchasable Coding Plan tier; Lite stopped renewing '
                 'on 2026-04-13.'),
    ),
    'tencent_coding_plan': (
        PlanTier('Lite', 40.0, 'CNY', UNIT_PLAN,
                 'https://cloud.tencent.com.cn/document/product/1823/130092',
                 '2026-11-25'),
        PlanTier('Pro', 200.0, 'CNY', UNIT_PLAN,
                 'https://cloud.tencent.com.cn/document/product/1823/130092',
                 '2026-11-25'),
    ),
    'opencode_go': (
        PlanTier('Go', 10.0, 'USD', UNIT_PLAN,
                 'https://opencode.ai/docs/console/go/', '2026-11-25'),
        PlanTier('Go Plus', 40.0, 'USD', UNIT_PLAN,
                 'https://opencode.ai/docs/console/go/', '2026-11-25'),
        PlanTier('Go Teams', 20.0, 'USD', UNIT_MEMBER,
                 'https://opencode.ai/docs/console/go/', '2026-11-25',
                 'Per member per month; two-member minimum.'),
    ),
}

MISSING_NOT_PUBLISHED = 'not_published'
MISSING_TIER_UNKNOWN = 'tier_unknown'
MISSING_EXCHANGE_RATE = 'exchange_rate_unavailable'
MISSING_ACCOUNT = 'account_not_connected'


def _exchange_rate() -> dict:
    """The shared USD→CNY display rate, with its source and capture time."""
    from lib.pricing import get_pricing_data

    try:
        data = get_pricing_data()
    except Exception:
        return {'usdToCny': None, 'source': 'unavailable', 'updatedAt': 0}
    rates = data.get('usdRates') if isinstance(data, dict) else None
    value = (rates or {}).get('CNY') if isinstance(rates, dict) else None
    if value is None:
        value = data.get('usdToCny') if isinstance(data, dict) else None
    rate = None
    if (not isinstance(value, bool)
            and isinstance(value, (int, float))
            and math.isfinite(value) and value > 0):
        rate = float(value)
    updated = data.get('exchangeRateUpdated') if isinstance(data, dict) else 0
    return {
        'usdToCny': rate,
        'source': str(data.get('exchangeRateSource') or 'unavailable')
                  if isinstance(data, dict) else 'unavailable',
        'updatedAt': int(updated or 0),
    }


def _amount_usd(amount: float, currency: str, rate: float | None) -> float | None:
    if currency == 'USD':
        return round(float(amount), 6)
    if currency == 'CNY' and rate:
        return round(float(amount) / rate, 6)
    return None


def _tier_payload(tier: PlanTier, rate: float | None) -> dict:
    amount_usd = _amount_usd(tier.amount, tier.currency, rate)
    row = {
        'name': tier.name,
        'amount': tier.amount,
        'currency': tier.currency,
        'period': PERIOD_MONTH,
        'unit': tier.unit,
        'sourceUrl': tier.source_url,
        'checkedAt': tier.checked_at,
    }
    if amount_usd is not None:
        row['amountUsd'] = amount_usd
    if tier.note:
        row['note'] = tier.note
    return row


def subscription_price(provider: str, rate: float | None) -> dict:
    """One provider's entitlement price state; never guesses a tier."""
    tiers = SUBSCRIPTION_PRICES.get(str(provider or ''))
    if not tiers:
        return {'status': 'unknown', 'tiers': [],
                'missing': MISSING_NOT_PUBLISHED}
    payload = [_tier_payload(tier, rate) for tier in tiers]
    if len(payload) > 1:
        return {'status': 'ambiguous', 'tiers': payload,
                'missing': MISSING_TIER_UNKNOWN}
    if 'amountUsd' not in payload[0]:
        return {'status': 'unknown', 'tiers': payload,
                'missing': MISSING_EXCHANGE_RATE}
    return {'status': 'known', 'tiers': payload, 'selected': payload[0]}


def build_subscription_pricing(subscriptions) -> dict:
    """Project every directory subscription's price state.

    ``monthlyPriceUsd`` multiplies one plan's price by its connected account
    count.  A plan key is a separately purchased subscription (vendors forbid
    sharing it), and a ChatGPT account is its own plan; a plan with zero
    accounts has no current charge.  An ambiguous tier never multiplies.
    """
    exchange = _exchange_rate()
    providers: dict[str, dict] = {}
    for row in subscriptions or ():
        if not isinstance(row, dict):
            continue
        provider = str(row.get('provider') or '')
        if not provider:
            continue
        pricing = subscription_price(provider, exchange.get('usdToCny'))
        account_count = row.get('account_count')
        account_count = (account_count if type(account_count) is int
                         and account_count > 0 else 0)
        pricing['accountCount'] = account_count
        selected = pricing.get('selected')
        if selected is not None and account_count:
            pricing['monthlyPriceUsd'] = round(
                float(selected['amountUsd']) * account_count, 6)
        elif selected is not None:
            # A published price with no connected account has no current fee;
            # keep it out of the ranking instead of pricing a phantom plan.
            pricing['missing'] = MISSING_ACCOUNT
        providers[provider] = pricing
    return {'exchangeRate': exchange, 'providers': providers}


__all__ = [
    'MISSING_ACCOUNT',
    'MISSING_EXCHANGE_RATE',
    'MISSING_NOT_PUBLISHED',
    'MISSING_TIER_UNKNOWN',
    'PERIOD_MONTH',
    'SUBSCRIPTION_PRICES',
    'PlanTier',
    'build_subscription_pricing',
    'subscription_price',
]
