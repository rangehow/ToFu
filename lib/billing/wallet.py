"""Atomic wallet operations backed exclusively by ``storage.v1`` (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass

from lib.billing import _rust_bridge
from lib.ids import short_id
from lib.log import audit_log
from lib.storage import get_storage_client


class BillingError(Exception):
    """Base class for billing-layer failures."""


class InsufficientFunds(BillingError):
    def __init__(self, user_id: str, balance_micro: int, needed_micro: int):
        super().__init__(f'Insufficient funds for user={user_id}: balance={balance_micro} µ, needed={needed_micro} µ')
        self.user_id, self.balance_micro, self.needed_micro = user_id, balance_micro, needed_micro


@dataclass(frozen=True)
class WalletSnapshot:
    user_id: str
    balance_micro: int
    currency: str
    low_balance_alert_micro: int
    updated_at: int

    @classmethod
    def from_document(cls, value: dict) -> 'WalletSnapshot':
        return cls(str(value['user_id']), int(value['balance_micro']), str(value['currency']), int(value['low_balance_alert_micro']), int(value['updated_at']))


def _stable_id(prefix: str, *parts: object) -> str:
    return str(_rust_bridge.call('bill_stable_id', {'prefix': prefix, 'parts': [str(p) for p in parts]}))


def get_wallet(user_id: str) -> WalletSnapshot:
    if not user_id:
        raise ValueError('user_id required')
    return WalletSnapshot.from_document(get_storage_client().query('billing.wallet.get', {'user_id': user_id}, deadline=2.0))


def get_balance(user_id: str) -> int:
    return get_wallet(user_id).balance_micro


def _execute_apply(mode: str, user_id: str, amount_micro: int, *, kind: str, ref_type: str, ref_id: str, note: str, allow_negative: bool = False) -> WalletSnapshot:
    prepared = _rust_bridge.call('bill_wallet_prepare_apply', {
        'mode': mode, 'user_id': user_id or '', 'amount_micro': int(amount_micro), 'kind': kind,
        'ref_type': ref_type, 'ref_id': ref_id, 'note': note, 'allow_negative': bool(allow_negative),
        'fallback_ledger_id': '' if (ref_type and ref_id) else short_id('led_'),
    })
    payload = prepared['payload']
    result = get_storage_client(write=True).command('billing.wallet.apply', payload, prepared['command_id'], deadline=5.0)
    interp = _rust_bridge.call('bill_wallet_interpret_apply', {'user_id': user_id, 'result': result}, sanitize=True, strict=False)
    wallet = WalletSnapshot.from_document(result['wallet'])
    if interp.get('applied'):
        audit_log('billing_' + kind, user_id=user_id, ref_id=ref_id, amount_micro=payload['amount_micro'], balance_after_micro=wallet.balance_micro)
    return wallet


def deposit(user_id: str, amount_micro: int, *, kind: str = 'topup', ref_type: str = '', ref_id: str = '', note: str = '') -> WalletSnapshot:
    return _execute_apply('deposit', user_id, amount_micro, kind=kind, ref_type=ref_type, ref_id=ref_id, note=note)


def debit(user_id: str, amount_micro: int, *, kind: str = 'debit', ref_type: str = '', ref_id: str = '', note: str = '', allow_negative: bool = False) -> WalletSnapshot:
    return _execute_apply('debit', user_id, amount_micro, kind=kind, ref_type=ref_type, ref_id=ref_id, note=note, allow_negative=allow_negative)


def reserve(user_id: str, amount_micro: int, *, ref_id: str, note: str = '') -> WalletSnapshot:
    return debit(user_id, amount_micro, kind='reserve', ref_type='reserve', ref_id=ref_id, note=note)


def reserve_release(user_id: str, amount_micro: int, *, ref_id: str, note: str = '') -> WalletSnapshot:
    return deposit(user_id, amount_micro, kind='reserve_release', ref_type='reserve', ref_id=ref_id, note=note)


def settle(user_id: str, *, reserved_micro: int, actual_micro: int, ref_id: str, note: str = '') -> WalletSnapshot:
    prepared = _rust_bridge.call('bill_wallet_prepare_settle', {'user_id': user_id or '', 'reserved_micro': int(reserved_micro), 'actual_micro': int(actual_micro), 'ref_id': ref_id or '', 'note': note})
    result = get_storage_client(write=True).command('billing.wallet.settle', prepared['payload'], prepared['command_id'], deadline=5.0)
    wallet = WalletSnapshot.from_document(result['wallet'])
    if result.get('applied'):
        audit_log('billing_settle', user_id=user_id, ref_id=ref_id, reserved_micro=reserved_micro, actual_micro=actual_micro, balance_after_micro=wallet.balance_micro)
    return wallet


def new_ref_id(prefix: str = 'ref') -> str:
    return short_id(f'{prefix}_')


__all__ = ['BillingError', 'InsufficientFunds', 'WalletSnapshot', 'debit', 'deposit', 'get_balance', 'get_wallet', 'new_ref_id', 'reserve', 'reserve_release', 'settle']
