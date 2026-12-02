"""Alipay page-pay orders and authenticated callbacks over shared settlement (Rust-backed)."""

from __future__ import annotations

from decimal import Decimal
import time
from typing import Tuple
import urllib.parse
import uuid

from lib.billing import _rust_bridge
from lib.log import get_logger
from . import _common, alipay_protocol

logger = get_logger(__name__)


def _alipay_settings() -> dict:
    value = _common._payments_settings().get('alipay')
    return value if isinstance(value, dict) else {}


def create_alipay_order(*, user_id: str, amount_yuan: Decimal | str | int | float, subject: str = 'Tofu Relay credit top-up', notify_url: str, return_url: str = '') -> Tuple[str, str]:
    settings = _alipay_settings()
    out_trade_no = 'tofu_' + uuid.uuid4().hex
    built = _rust_bridge.call('bill_alipay_build_order_params', {
        'settings': settings, 'amount_yuan': str(amount_yuan) if isinstance(amount_yuan, Decimal) else amount_yuan,
        'out_trade_no': out_trade_no, 'subject': subject, 'notify_url': notify_url,
        'return_url': return_url, 'timestamp': time.strftime('%Y-%m-%d %H:%M:%S'),
    }, strict=False)
    params = dict(built['params'])
    params['sign'] = alipay_protocol.sign_page_pay(params, settings['private_key_pem'])
    _common.record_payment(user_id=user_id, provider='alipay', provider_id=out_trade_no, amount_minor=int(built['amount_minor']), currency='CNY', raw={'app_id': built['app_id'], 'seller_id': built['seller_id']}, status='pending')
    return out_trade_no, f"{built['gateway']}?{urllib.parse.urlencode(params)}"


def handle_alipay_notify(form: dict) -> Tuple[int, str]:
    settings = _alipay_settings()
    if any(not isinstance(settings.get(k), str) or not settings[k].strip() for k in ('app_id', 'seller_id', 'alipay_public_key_pem')):
        return 400, 'fail'
    try:
        payment = alipay_protocol.admit_notification(form, app_id=settings['app_id'], seller_id=settings['seller_id'], public_key_pem=settings['alipay_public_key_pem'])
    except ValueError:
        return 400, 'fail'
    if payment is None:
        return 200, 'success'
    rec = _common.find_by_provider_id('alipay', payment.provider_id)
    if rec is None or not _rust_bridge.call('bill_alipay_match_order', {
        'record': {'currency': rec.currency, 'amount_minor': rec.amount_minor, 'status': rec.status, 'raw': rec.raw},
        'payment': {'amount_minor': payment.amount_minor, 'app_id': payment.app_id, 'seller_id': payment.seller_id},
    }):
        return 400, 'fail'
    _common.mark_payment_settled(rec.id, raw=form)
    return 200, 'success'


__all__ = ['create_alipay_order', 'handle_alipay_notify']
