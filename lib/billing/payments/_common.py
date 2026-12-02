"""Payment row lifecycle implemented as atomic semantic storage commands (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass
from decimal import Decimal
import json
from typing import List, Optional
import uuid

from lib.billing import _rust_bridge
from lib.config_dir import config_path
from lib.json_store import read_json
from lib.log import audit_log, get_logger
from lib.storage import get_storage_client
from .amounts import credit_micro, positive_decimal

logger = get_logger(__name__)
_DEFAULT_CREDIT_PER_MINOR_UNIT = 1.0


def _payments_settings() -> dict:
    raw = read_json(config_path('payments.json'), default={'stripe': {}, 'alipay': {}, 'credit_per_minor_unit': _DEFAULT_CREDIT_PER_MINOR_UNIT})
    return raw if isinstance(raw, dict) else {}


def credit_per_minor_unit() -> Decimal:
    return positive_decimal(_payments_settings().get('credit_per_minor_unit', _DEFAULT_CREDIT_PER_MINOR_UNIT), field='credit_per_minor_unit')


def minor_to_micro(amount_minor: int) -> int:
    return credit_micro(amount_minor, credit_per_minor_unit())


@dataclass(frozen=True)
class PaymentRecord:
    id: str
    user_id: str
    provider: str
    provider_id: str
    amount_minor: int
    currency: str
    credit_micro: int
    status: str
    created_at: int
    settled_at: int
    raw: dict

    @classmethod
    def from_row(cls, row) -> 'PaymentRecord':
        raw = row.get('raw') or {}
        if not isinstance(raw, dict):
            try:
                raw = json.loads(raw)
            except (json.JSONDecodeError, TypeError):
                raw = {}
        return cls(
            id=str(row['id']), user_id=str(row['user_id']), provider=str(row['provider']),
            provider_id=str(row.get('provider_id') or ''), amount_minor=int(row['amount_minor']),
            currency=str(row['currency']), credit_micro=int(row['credit_micro']),
            status=str(row['status']), created_at=int(row['created_at']),
            settled_at=int(row['settled_at']), raw=raw,
        )


def _stable_id(prefix: str, *parts: object) -> str:
    return str(_rust_bridge.call('bill_stable_id', {'prefix': prefix, 'parts': [str(p) for p in parts]}))


def _command_id(operation: str, payload: dict) -> str:
    return str(_rust_bridge.call('bill_command_id', {'operation': operation, 'payload': payload}))


def find_by_provider_id(provider: str, provider_id: str) -> Optional[PaymentRecord]:
    if not provider_id:
        return None
    value = get_storage_client().query('billing.payment.find', {'provider': provider, 'provider_id': provider_id}, deadline=2.0)
    return PaymentRecord.from_row(value) if value is not None else None


def record_payment(*, user_id: str, provider: str, provider_id: str, amount_minor: int, currency: str, raw: Optional[dict] = None, status: str = 'pending') -> PaymentRecord:
    return _record_payment(payment_id='', user_id=user_id, provider=provider, provider_id=provider_id, amount_minor=amount_minor, currency=currency, raw=raw, status=status, require_provider_id=True)


def prepare_payment(*, user_id: str, provider: str, amount_minor: int, currency: str) -> PaymentRecord:
    return _record_payment(payment_id='pay_' + uuid.uuid4().hex, user_id=user_id, provider=provider, provider_id='', amount_minor=amount_minor, currency=currency, raw=None, status='pending', require_provider_id=False)


def _record_payment(*, payment_id: str, user_id: str, provider: str, provider_id: str, amount_minor: int, currency: str, raw: Optional[dict], status: str, require_provider_id: bool = False) -> PaymentRecord:
    prepared = _rust_bridge.call('bill_payment_prepare_record', {
        'payment_id': payment_id, 'user_id': user_id, 'provider': provider, 'provider_id': provider_id,
        'amount_minor': amount_minor, 'currency': currency, 'rate': str(credit_per_minor_unit()),
        'raw': dict(raw or {}), 'status': status, 'require_provider_id': require_provider_id,
    })
    result = get_storage_client(write=True).command('billing.payment.record', prepared['payload'], prepared['command_id'], deadline=5.0)
    payment = PaymentRecord.from_row(result['payment'])
    if result.get('created'):
        audit_log('payment_recorded', payment_id=payment.id, user_id=user_id, provider=provider, provider_id=provider_id, amount_minor=amount_minor, status=status)
    return payment


def bind_payment(payment_id: str, *, user_id: str, provider: str, provider_id: str, amount_minor: int, currency: str, legacy_session_id: str = '') -> Optional[PaymentRecord]:
    prepared = _rust_bridge.call('bill_payment_prepare_bind', {
        'payment_id': payment_id, 'user_id': user_id, 'provider': provider, 'provider_id': provider_id,
        'amount_minor': amount_minor, 'currency': currency, 'legacy_session_id': legacy_session_id,
    })
    result = get_storage_client(write=True).command('billing.payment.bind', prepared['payload'], prepared['command_id'], deadline=5.0)
    return PaymentRecord.from_row(result['payment']) if result['accepted'] else None


def mark_payment_settled(payment_id: str, *, raw: Optional[dict] = None) -> None:
    prepared = _rust_bridge.call('bill_payment_prepare_settle', {'payment_id': payment_id or '', 'raw': dict(raw) if raw is not None else None})
    result = get_storage_client(write=True).command('billing.payment.settle', prepared['payload'], prepared['command_id'], deadline=5.0)
    if not result.get('found'):
        logger.warning('[Payments] settle: unknown payment %s', payment_id)
        return
    if result.get('settled'):
        payment = PaymentRecord.from_row(result['payment'])
        audit_log('payment_settled', payment_id=payment_id, user_id=payment.user_id, provider=payment.provider, credit_micro=payment.credit_micro)


def list_payments(*, user_id: str = '', provider: str = '', status: str = '', limit: int = 100, offset: int = 0) -> List[PaymentRecord]:
    rows = get_storage_client().query('billing.payment.list', {'user_id': user_id, 'provider': provider, 'status': status, 'limit': int(limit), 'offset': int(offset)}, deadline=5.0)
    return [PaymentRecord.from_row(row) for row in rows]


__all__ = ['PaymentRecord', '_payments_settings', 'credit_per_minor_unit', 'find_by_provider_id', 'list_payments', 'mark_payment_settled', 'minor_to_micro', 'record_payment', 'prepare_payment', 'bind_payment']
