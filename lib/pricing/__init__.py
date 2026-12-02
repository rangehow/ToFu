"""Pricing — model pricing tables, provider overrides, and background refresh facade."""

from lib.pricing._peak import peak_multiplier  # noqa: F401
from lib.pricing._provider import (  # noqa: F401
    _provider_pricing_lock, build_rate_card, clear_provider_pricing, declared_pricing,
    first_pricing_increase_boundary, get_provider_pricing_snapshot, lookup_pricing,
    normalize_pricing, set_provider_pricing,
)
from lib.pricing._refresh import (  # noqa: F401
    _do_update_pricing, _fetch_exchange_rates, _fetch_model_pricing_online, _pricing_data,
    _pricing_lock, _refresh_lock, _update_pricing_locked, get_model_price_display_policy,
    get_pricing_data, refresh_pricing_async, stop_pricing_refresh,
)
from lib.pricing._revision import pricing_revision  # noqa: F401
from lib.pricing._tables import DEFAULT_USD_CNY_RATE, DEFAULT_USD_DISPLAY_RATES, pricing_for_model  # noqa: F401

__all__ = [
    'DEFAULT_USD_CNY_RATE', 'DEFAULT_USD_DISPLAY_RATES', 'MODEL_PRICING', 'QWEN_PRICING_CNY',
    'pricing_for_model', 'PROVIDER_PRICING', 'set_provider_pricing', 'declared_pricing',
    'clear_provider_pricing', 'lookup_pricing', 'get_provider_pricing_snapshot',
    'normalize_pricing', 'build_rate_card', 'first_pricing_increase_boundary',
    'peak_multiplier', 'pricing_revision', 'get_model_price_display_policy',
    'get_pricing_data', 'refresh_pricing_async', 'stop_pricing_refresh',
]


def __getattr__(name: str):
    if name in ('MODEL_PRICING', 'QWEN_PRICING_CNY'):
        from lib.pricing import _tables
        return getattr(_tables, name)
    if name == 'PROVIDER_PRICING':
        from lib.pricing import _provider
        return getattr(_provider, name)
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


def __dir__() -> list[str]:
    return sorted(set(globals()) | set(__all__))
