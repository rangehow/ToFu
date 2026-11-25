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
    # ChatGPT plans are bought per account, not per workspace.  The Codex OAuth
    # token's ``chatgpt_plan_type`` claim distinguishes ``plus`` from ``pro``
    # but not which Pro plan was bought, so Pro always needs an explicit choice.
    'codex': (
        PlanTier('Plus', 20.0, 'USD', UNIT_PLAN,
                 'https://help.openai.com/en/articles/6950777-what-is-chatgpt-plus',
                 '2026-11-25'),
        PlanTier('Pro 100', 100.0, 'USD', UNIT_PLAN,
                 'https://help.openai.com/en/articles/9793128-what-is-chatgpt-pro',
                 '2026-11-25'),
        PlanTier('Pro 200', 200.0, 'USD', UNIT_PLAN,
                 'https://help.openai.com/en/articles/9793128-what-is-chatgpt-pro',
                 '2026-11-25'),
        PlanTier('Pro 500', 500.0, 'USD', UNIT_PLAN,
                 'https://help.openai.com/en/articles/9793128-what-is-chatgpt-pro',
                 '2026-11-25'),
    ),
    'claude': (
        PlanTier('Pro', 20.0, 'USD', UNIT_PLAN,
                 'https://support.claude.com/en/articles/8325606-what-is-claude-pro',
                 '2026-11-25'),
        PlanTier('Max', 100.0, 'USD', UNIT_PLAN,
                 'https://support.claude.com/en/articles/11049741-what-is-the-max-plan',
                 '2026-11-25'),
        PlanTier('Ultra', 200.0, 'USD', UNIT_PLAN,
                 'https://support.claude.com/en/articles/17728952-what-is-the-ultra-plan',
                 '2026-11-25'),
    ),
    # Kimi sells region-specific memberships; the official help centre lists
    # the China plans in CNY and the shared display rate converts them.  Kimi
    # Code is included from Plus upward; Go does not include it.
    'kimi': (
        PlanTier('Plus', 99.0, 'CNY', UNIT_PLAN,
                 'https://www.kimi.com/en/help/membership/membership-pricing',
                 '2026-11-25', 'China membership plan; Kimi Code included.'),
        PlanTier('Pro', 199.0, 'CNY', UNIT_PLAN,
                 'https://www.kimi.com/en/help/membership/membership-pricing',
                 '2026-11-25', 'China membership plan; Kimi Code included.'),
        PlanTier('Max', 699.0, 'CNY', UNIT_PLAN,
                 'https://www.kimi.com/en/help/membership/membership-pricing',
                 '2026-11-25', 'China membership plan; Kimi Code included.'),
        PlanTier('Ultra', 1399.0, 'CNY', UNIT_PLAN,
                 'https://www.kimi.com/en/help/membership/membership-pricing',
                 '2026-11-25', 'China membership plan; Kimi Code included.'),
    ),
}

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


def subscription_price(provider: str, rate: float | None,
                       selected_tier: str | None = None, *,
                       cleared: bool = False) -> dict:
    """One provider's entitlement price state; never guesses a tier.

    ``selected_tier`` is the owner's explicit choice.  ``cleared`` records an
    explicit clear, which suppresses any provider-side hint and stays
    unranked.  With neither, one published tier is unambiguous; several tiers
    stay ``ambiguous`` until the owner chooses.
    """
    tiers = SUBSCRIPTION_PRICES.get(str(provider or ''))
    if not tiers:
        return {'status': 'unknown', 'tiers': [],
                'missing': MISSING_NOT_PUBLISHED}
    payload = [_tier_payload(tier, rate) for tier in tiers]
    if cleared:
        return {'status': 'unknown', 'tiers': payload,
                'missing': MISSING_TIER_CLEARED}
    if selected_tier is not None:
        match = next((tier for tier in payload
                      if tier['name'] == selected_tier), None)
        if match is None:
            return {'status': 'unknown', 'tiers': payload,
                    'missing': MISSING_TIER_SELECTION_INVALID,
                    'selectedTier': selected_tier}
        if 'amountUsd' not in match:
            return {'status': 'unknown', 'tiers': payload,
                    'missing': MISSING_EXCHANGE_RATE,
                    'selectedTier': selected_tier}
        return {'status': 'known', 'tiers': payload, 'selected': match,
                'selectionSource': 'owner'}
    if len(payload) > 1:
        return {'status': 'ambiguous', 'tiers': payload,
                'missing': MISSING_TIER_UNKNOWN}
    if 'amountUsd' not in payload[0]:
        return {'status': 'unknown', 'tiers': payload,
                'missing': MISSING_EXCHANGE_RATE}
    return {'status': 'known', 'tiers': payload, 'selected': payload[0],
            'selectionSource': 'published'}


def build_subscription_pricing(subscriptions, selections=None, detected=None) -> dict:
    """Project every directory subscription's price state.

    ``monthlyPriceUsd`` multiplies one plan's price by its connected account
    count.  A plan key is a separately purchased subscription (vendors forbid
    sharing it), and a ChatGPT account is its own plan; a plan with zero
    accounts has no current charge.  An ambiguous tier never multiplies.

    ``selections`` is the owner's stored decision per provider: a tier name,
    or ``None`` for an explicit clear.  ``detected`` carries provider claims
    that name exactly one catalogue tier; it is consulted only when the owner
    made no decision for that provider.
    """
    exchange = _exchange_rate()
    selections = selections if isinstance(selections, dict) else {}
    detected = detected if isinstance(detected, dict) else {}
    providers: dict[str, dict] = {}
    for row in subscriptions or ():
        if not isinstance(row, dict):
            continue
        provider = str(row.get('provider') or '')
        if not provider:
            continue
        cleared = provider in selections and selections[provider] is None
        selected_tier = selections.get(provider) if provider in selections else None
        detection = (detected.get(provider)
                     if provider not in selections and not cleared else None)
        source = 'owner' if selected_tier is not None else None
        basis = ''
        if (source is None and isinstance(detection, dict)
                and detection.get('tier')):
            selected_tier = detection['tier']
            source = 'provider'
            basis = str(detection.get('basis') or '')
        pricing = subscription_price(
            provider, exchange.get('usdToCny'), selected_tier, cleared=cleared)
        if source and pricing.get('status') == 'known':
            pricing['selectionSource'] = source
            if basis:
                pricing['selectionBasis'] = basis
        if (isinstance(detection, dict) and detection.get('note')
                and not cleared):
            pricing['detectionNote'] = str(detection['note'])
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
    'MISSING_TIER_CLEARED',
    'MISSING_TIER_SELECTION_INVALID',
    'MISSING_TIER_UNKNOWN',
    'PERIOD_MONTH',
    'SUBSCRIPTION_PRICES',
    'PlanTier',
    'build_subscription_pricing',
    'subscription_price',
]
