"""Redemption-code repository over atomic Sidecar billing operations (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass
import time
from typing import Iterable

from lib.billing import _rust_bridge
from lib.ids import short_id
from lib.storage import get_storage_client
from .wallet import WalletSnapshot


class RedeemCodeError(ValueError):
    """Base class for a user-correctable redemption failure."""


class RedeemCodeNotFound(RedeemCodeError):
    pass


class RedeemCodeExpired(RedeemCodeError):
    pass


class RedeemCodeAlreadyUsed(RedeemCodeError):
    pass


@dataclass(frozen=True)
class RedeemCode:
    code: str
    amount_micro: int
    batch: str
    created_by: str
    created_at: int
    expires_at: int
    redeemed_by: str
    redeemed_at: int
    note: str

    @classmethod
    def from_document(cls, value: dict) -> 'RedeemCode':
        return cls(
            str(value['code']), int(value['amount_micro']), str(value.get('batch') or ''),
            str(value.get('created_by') or ''), int(value.get('created_at') or 0),
            int(value.get('expires_at') or 0), str(value.get('redeemed_by') or ''),
            int(value.get('redeemed_at') or 0), str(value.get('note') or ''),
        )


@dataclass(frozen=True)
class Redemption:
    code: RedeemCode
    wallet: WalletSnapshot


def mint_codes(codes: Iterable[str], *, amount_micro: int, batch: str, created_by: str = '', created_at: int | None = None, expires_at: int = 0, note: str = '') -> list[str]:
    payload = {'codes': list(codes), 'amount_micro': int(amount_micro), 'batch': batch, 'created_by': created_by, 'created_at': int(time.time()) if created_at is None else int(created_at), 'expires_at': int(expires_at), 'note': note}
    prepared = _rust_bridge.call('bill_redeem_prepare_mint', {'payload': payload})
    result = get_storage_client(write=True).command('billing.redeem_codes.mint', payload, prepared['command_id'], deadline=10.0)
    return [str(code) for code in result['codes']]


def redeem_code(code: str, *, user_id: str, redeemed_at: int | None = None) -> Redemption:
    now = int(time.time()) if redeemed_at is None else int(redeemed_at)
    prepared = _rust_bridge.call('bill_redeem_prepare_apply', {'code': code, 'user_id': user_id, 'redeemed_at': now})
    result = get_storage_client(write=True).command('billing.redeem_code.apply', prepared['payload'], short_id('billing_redeem_cmd_'), deadline=5.0)
    _rust_bridge.call('bill_redeem_interpret', {'status': result.get('status') or ''})
    return Redemption(RedeemCode.from_document(result['code']), WalletSnapshot.from_document(result['wallet']))


def list_codes(*, batch: str = '', status: str = 'all', limit: int = 100, offset: int = 0) -> list[RedeemCode]:
    rows = get_storage_client().query('billing.redeem_codes.list', {'batch': batch, 'status': status, 'limit': int(limit), 'offset': int(offset)}, deadline=5.0)
    return [RedeemCode.from_document(dict(row)) for row in rows]


__all__ = ['RedeemCode', 'RedeemCodeAlreadyUsed', 'RedeemCodeError', 'RedeemCodeExpired', 'RedeemCodeNotFound', 'Redemption', 'list_codes', 'mint_codes', 'redeem_code']
