"""lib.billing — Multi-tenant credit accounting for the Tofu relay.

Uses PEP 562 lazy attribute resolution so importing `lib.billing._rust_bridge`
from storage-free contexts (such as the `tofu-agent` wheel) incurs zero storage
or heavy submodule side effects while preserving the full public surface and
monkeypatch compatibility on `lib.billing`.
"""

from __future__ import annotations

import importlib

_LAZY_EXPORTS: dict[str, tuple[str, str]] = {
    # pricing
    'ModelPrice': ('lib.billing.pricing', 'ModelPrice'),
    'get_price': ('lib.billing.pricing', 'get_price'),
    'list_prices': ('lib.billing.pricing', 'list_prices'),
    'reload_pricing': ('lib.billing.pricing', 'reload_pricing'),
    'save_margin': ('lib.billing.pricing', 'save_margin'),
    'PricingError': ('lib.billing.pricing', 'PricingError'),
    # cost
    'compute_request_cost': ('lib.billing.cost', 'compute_request_cost'),
    'estimate_request_cost': ('lib.billing.cost', 'estimate_request_cost'),
    'format_credits': ('lib.billing.cost', 'format_credits'),
    'micro_to_credits': ('lib.billing.cost', 'micro_to_credits'),
    'credits_to_micro': ('lib.billing.cost', 'credits_to_micro'),
    # ledger
    'LedgerEntry': ('lib.billing.ledger', 'LedgerEntry'),
    'LEDGER_KINDS': ('lib.billing.ledger', 'LEDGER_KINDS'),
    'append_entry': ('lib.billing.ledger', 'append_entry'),
    'list_entries': ('lib.billing.ledger', 'list_entries'),
    # wallet
    'BillingError': ('lib.billing.wallet', 'BillingError'),
    'InsufficientFunds': ('lib.billing.wallet', 'InsufficientFunds'),
    'debit': ('lib.billing.wallet', 'debit'),
    'deposit': ('lib.billing.wallet', 'deposit'),
    'get_balance': ('lib.billing.wallet', 'get_balance'),
    'get_wallet': ('lib.billing.wallet', 'get_wallet'),
    'reserve': ('lib.billing.wallet', 'reserve'),
    'reserve_release': ('lib.billing.wallet', 'reserve_release'),
    'settle': ('lib.billing.wallet', 'settle'),
    'sweep_stale_reserves': ('lib.billing.wallet_janitor', 'sweep_stale_reserves'),
    # redemption codes
    'RedeemCode': ('lib.billing.redeem_codes', 'RedeemCode'),
    'RedeemCodeAlreadyUsed': ('lib.billing.redeem_codes', 'RedeemCodeAlreadyUsed'),
    'RedeemCodeExpired': ('lib.billing.redeem_codes', 'RedeemCodeExpired'),
    'RedeemCodeNotFound': ('lib.billing.redeem_codes', 'RedeemCodeNotFound'),
    'Redemption': ('lib.billing.redeem_codes', 'Redemption'),
    'list_redeem_codes': ('lib.billing.redeem_codes', 'list_codes'),
    'mint_redeem_codes': ('lib.billing.redeem_codes', 'mint_codes'),
    'redeem_code': ('lib.billing.redeem_codes', 'redeem_code'),
    # users
    'create_user': ('lib.billing.users', 'create_user'),
    'find_user': ('lib.billing.users', 'find_user'),
    'get_user': ('lib.billing.users', 'get_user'),
    'list_users': ('lib.billing.users', 'list_users'),
    'set_user_status': ('lib.billing.users', 'set_user_status'),
    'update_user_role': ('lib.billing.users', 'update_user_role'),
}

_LAZY_SUBMODULES = frozenset({
    'cost', 'cost_types', 'generated_billing_contract', 'janitor', 'ledger',
    'native_actor_fees', 'native_admission', 'native_aggregate_fees',
    'native_cost', 'native_settlement', 'payments', 'pricing', 'redeem_codes',
    'request_flow', 'request_settlement', 'reservation_admission', 'users',
    'wallet', 'wallet_janitor',
})

__all__ = list(_LAZY_EXPORTS)


def __getattr__(name: str):
    spec = _LAZY_EXPORTS.get(name)
    if spec is not None:
        mod_name, attr_name = spec
        value = getattr(importlib.import_module(mod_name), attr_name)
        globals()[name] = value
        return value
    if name in _LAZY_SUBMODULES:
        mod = importlib.import_module(f'lib.billing.{name}')
        globals()[name] = mod
        return mod
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


def __dir__() -> list[str]:
    return sorted(set(globals()) | set(__all__) | _LAZY_SUBMODULES)
