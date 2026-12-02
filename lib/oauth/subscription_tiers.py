"""Owner-selected official plan tier per subscription.

Single-path pure-Rust authority via ``packages/tofu-oauth``.
"""
from __future__ import annotations

from lib.model_routing.domain import ModelRoutingError
from lib.oauth._rust_bridge import call as _rust_call

TIER_FIELD = 'subscription_tiers'
PROVIDER_PATTERN = r'[a-z0-9][a-z0-9_.-]{0,63}'


def _invalid():
    return ModelRoutingError('Invalid subscription tier selection', field=TIER_FIELD)


def normalize_subscription_tiers(value):
    """Validate the private provider → tier-name map; ``None`` is a clear."""
    if not isinstance(value, dict) or not all(isinstance(k, str) for k in value):
        raise _invalid()
    return dict(_rust_call('normalize_subscription_tiers', {'value': value}))


def tier_selections(document):
    """The owner's stored decisions; ``None`` is an explicit clear."""
    return dict(_rust_call('tier_selections', {'document': document}, sanitize=True))


def retain_private_tiers(candidate, current, *, tier_mutation):
    """Preserve owner tier decisions on generic aggregate writes."""
    if tier_mutation:
        return candidate
    return _rust_call('retain_private_tiers', {
        'candidate': candidate,
        'current': current,
        'tier_mutation': bool(tier_mutation),
    })


def selectable_tiers(provider):
    """The catalogue tiers an owner may choose between, or a typed refusal."""
    from lib.oauth.subscription_pricing import SUBSCRIPTION_PRICES

    key = str(provider or '')
    _rust_call('selectable_tier_names', {'provider': key})
    return SUBSCRIPTION_PRICES[key]


def validate_tier(provider, tier):
    """Accept only an exact catalogue tier of a multi-tier subscription."""
    return str(_rust_call('validate_tier', {
        'provider': str(provider or ''),
        'tier': tier if isinstance(tier, str) else None,
    }))


def detect_tiers(subscriptions):
    """Provider claims that name exactly one catalogue tier."""
    rows = [row for row in subscriptions or () if isinstance(row, dict)]
    codex = next((row for row in rows if str(row.get('provider') or '') == 'codex'), None)
    if (not codex or not codex.get('connected')
            or int(codex.get('account_count') or 0) != 1):
        return {}
    try:
        from lib.oauth.token_store import load_token

        token = load_token('codex') or {}
    except Exception:
        return {}
    return dict(_rust_call('detect_codex_tier', {
        'subscriptions': rows,
        'codex_token': token,
    }, sanitize=True))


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
