"""Owner-selected official plan tier per subscription.

The price catalogue (``subscription_pricing``) lists every officially
published monthly tier for a subscription.  Which one the owner bought is a
fact the local record and the provider credential do not carry, so it is
recorded explicitly as owner data on the revisioned model-routing aggregate
(``subscription_tiers``) through the same tenant/user-scoped repository as the
subscription accounts.

A stored value is the exact catalogue tier name; ``None`` records an explicit
clear so a provider-side hint can never silently re-rank a subscription the
owner cleared.  Absence means "no owner decision"; the read projection may then
adopt a provider claim only when it names exactly one catalogue tier.
"""
from __future__ import annotations

import re

from lib.model_routing.domain import ModelRoutingError

TIER_FIELD = 'subscription_tiers'
PROVIDER_PATTERN = r'[a-z0-9][a-z0-9_.-]{0,63}'
_PROVIDER_RE = re.compile(PROVIDER_PATTERN)
_MAX_TIER_CHARS = 128


def _invalid():
    return ModelRoutingError('Invalid subscription tier selection', field=TIER_FIELD)


def normalize_subscription_tiers(value):
    """Validate the private provider → tier-name map; ``None`` is a clear."""
    if not isinstance(value, dict):
        raise _invalid()
    normalized = {}
    for provider, tier in value.items():
        if not isinstance(provider, str) or not _PROVIDER_RE.fullmatch(provider):
            raise _invalid()
        if tier is None:
            normalized[provider] = None
            continue
        if (not isinstance(tier, str) or not tier or len(tier) > _MAX_TIER_CHARS
                or not tier.isprintable()):
            raise _invalid()
        normalized[provider] = tier
    return {key: normalized[key] for key in sorted(normalized)}


def tier_selections(document):
    """The owner's stored decisions; ``None`` is an explicit clear."""
    raw = document.get(TIER_FIELD) if isinstance(document, dict) else None
    return dict(raw) if isinstance(raw, dict) else {}


def retain_private_tiers(candidate, current, *, tier_mutation):
    """Preserve owner tier decisions on generic aggregate writes."""
    if tier_mutation:
        return candidate
    if TIER_FIELD in candidate and candidate[TIER_FIELD] != current.get(TIER_FIELD, {}):
        raise ModelRoutingError(
            'Subscription tier selections require their lifecycle service',
            kind='subscription_tier_lifecycle_required')
    if TIER_FIELD in current:
        return {**candidate, TIER_FIELD: current[TIER_FIELD]}
    return candidate


def selectable_tiers(provider):
    """The catalogue tiers an owner may choose between, or a typed refusal."""
    from lib.oauth.subscription_pricing import SUBSCRIPTION_PRICES

    tiers = SUBSCRIPTION_PRICES.get(str(provider or ''))
    if not tiers or len(tiers) < 2:
        raise ModelRoutingError(
            'This subscription publishes no selectable tier',
            kind='subscription_tier_invalid', field='tier')
    return tiers


def validate_tier(provider, tier):
    """Accept only an exact catalogue tier of a multi-tier subscription."""
    names = {row.name for row in selectable_tiers(provider)}
    if tier not in names:
        raise ModelRoutingError(
            'Unknown subscription tier', kind='subscription_tier_invalid',
            field='tier')
    return tier


def detect_tiers(subscriptions):
    """Provider claims that name exactly one catalogue tier.

    Codex's OAuth token carries OpenAI's ``chatgpt_plan_type`` claim.  It
    distinguishes ``plus`` from ``pro``, but ``pro`` now covers Pro 100, Pro 200
    and Pro 500, so only a claim that resolves to one catalogue tier is
    adopted.  Claude and Kimi expose no billing tier in their responses; plan
    keys (OpenCode Go, Tencent) expose meters, never a purchased tier.  Quota
    percentages are never used to infer a tier.

    The token store is the existing single-owner Codex credential source
    (``TODO(enterprise)`` in ``codex_shared_login``); a multi-account Codex
    subscription is ambiguous and always requires an explicit choice.
    """
    rows = {str(row.get('provider') or ''): row for row in subscriptions or ()
            if isinstance(row, dict)}
    codex = rows.get('codex')
    if (not codex or not codex.get('connected')
            or int(codex.get('account_count') or 0) != 1):
        return {}
    try:
        from lib.oauth.token_store import load_token

        token = load_token('codex') or {}
    except Exception:
        return {}
    plan_type = str(token.get('plan_type') or '').strip().lower()
    if not plan_type:
        return {}
    from lib.oauth.subscription_pricing import SUBSCRIPTION_PRICES

    names = [row.name for row in SUBSCRIPTION_PRICES.get('codex', ())]
    if plan_type == 'plus' and 'Plus' in names:
        return {'codex': {
            'tier': 'Plus',
            'basis': 'Codex token chatgpt_plan_type=plus',
        }}
    if plan_type == 'pro':
        candidates = [name for name in names if name.startswith('Pro ')]
        if candidates:
            return {'codex': {
                'tier': None,
                'note': ('Codex token reports chatgpt_plan_type=pro, which matches '
                         + ', '.join(candidates)
                         + '; select the purchased one.'),
            }}
    return {'codex': {
        'tier': None,
        'note': (f'Codex token reports chatgpt_plan_type={plan_type}, which has '
                 'no single published individual tier in the price catalogue.'),
    }}


__all__ = [
    'PROVIDER_PATTERN',
    'TIER_FIELD',
    'detect_tiers',
    'normalize_subscription_tiers',
    'retain_private_tiers',
    'selectable_tiers',
    'tier_selections',
    'validate_tier',
]
