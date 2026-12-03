"""Stripe checkout creation and authenticated payment settlement (Rust-backed)."""

from __future__ import annotations

import json
from typing import Tuple

from lib.billing import _rust_bridge
from lib.error_envelope import BadRequest
from lib.log import get_logger
from . import _common
from .stripe_events import currency_code, payment_facts, verify_signature

logger = get_logger(__name__)
_STRIPE_API_BASE = 'https://api.stripe.com/v1'


def _stripe_settings() -> dict:
    value = _common._payments_settings().get('stripe')
    return value if isinstance(value, dict) else {}


def handle_stripe_webhook(payload: bytes, sig_header: str) -> Tuple[int, dict]:
    secret = _stripe_settings().get('webhook_secret') or ''
    if not isinstance(secret, str) or not secret:
        logger.error('[Stripe] webhook_secret not configured — rejecting')
        return 400, {'ok': False, 'error': 'stripe_not_configured'}
    if not verify_signature(payload, sig_header, secret):
        return 400, {'ok': False, 'error': 'bad_signature'}
    try:
        event = json.loads(payload.decode('utf-8'))
        payment = payment_facts(event)
    except ValueError as exc:
        return 400, {'ok': False, 'error': f'malformed_payload: {exc}'}
    if isinstance(payment, str):
        return 200, {'ok': True, 'note': payment}
    if payment.payment_id:
        rec = _common.bind_payment(payment.payment_id, user_id=payment.user_id, provider='stripe', provider_id=payment.provider_id, amount_minor=payment.amount_minor, currency=payment.currency)
    else:
        rec = _common.find_by_provider_id('stripe', payment.provider_id)
        if rec is None and payment.checkout_session_id:
            legacy = _common.find_by_provider_id('stripe', payment.checkout_session_id)
            if legacy is not None:
                rec = _common.bind_payment(legacy.id, user_id=payment.user_id, provider='stripe', provider_id=payment.provider_id, amount_minor=payment.amount_minor, currency=payment.currency, legacy_session_id=payment.checkout_session_id)
        if rec is not None and not _rust_bridge.call('bill_stripe_match_legacy_record', {
            'record': {'user_id': rec.user_id, 'amount_minor': rec.amount_minor, 'currency': rec.currency, 'status': rec.status},
            'payment': {'user_id': payment.user_id, 'amount_minor': payment.amount_minor, 'currency': payment.currency},
        }):
            rec = None
    if rec is None:
        return 400, {'ok': False, 'error': 'payment_order_mismatch'}
    raw = {**event, 'checkout_session': rec.raw['checkout_session']} if rec.raw.get('checkout_session') else event
    _common.mark_payment_settled(rec.id, raw=raw)
    return 200, {'ok': True, 'payment_id': rec.id, 'credit_micro': rec.credit_micro}


async def create_stripe_checkout(*, user_id: str, amount_minor: int, currency: str = 'usd', success_url: str, cancel_url: str = '', product_name: str = 'Tofu Relay credit top-up') -> Tuple[str, str]:
    settings = _stripe_settings()
    validated = _rust_bridge.call('bill_stripe_build_checkout_form', {'phase': 'validate', 'settings': settings, 'success_url': success_url if isinstance(success_url, str) else '', 'currency': currency if isinstance(currency, str) else None}, sanitize=True, strict=False)
    quote = _common.prepare_payment(user_id=user_id, provider='stripe', amount_minor=amount_minor, currency=validated['currency'])
    form = _rust_bridge.call('bill_stripe_build_checkout_form', {
        'phase': 'build', 'settings': settings, 'success_url': success_url, 'cancel_url': cancel_url,
        'currency': quote.currency, 'quote_id': quote.id, 'user_id': quote.user_id, 'amount_minor': quote.amount_minor, 'product_name': product_name,
    })['form']
    from lib.http_transport.client import async_http_post
    try:
        resp = await async_http_post(f'{_STRIPE_API_BASE}/checkout/sessions', data=form, auth=(validated['secret_key'], ''), headers={'Content-Type': 'application/x-www-form-urlencoded', 'Idempotency-Key': quote.id})
    except Exception as e:
        raise RuntimeError(f'Stripe API request failed: {e}') from e
    if resp.status_code >= 400:
        try:
            err = (resp.json().get('error') or {}).get('message') or resp.text
        except Exception:
            err = resp.text
        if resp.status_code == 400:
            raise BadRequest(f'Stripe rejected checkout session: {err}')
        raise RuntimeError(f'Stripe rejected checkout session: {err}')
    try:
        body = resp.json()
    except ValueError as exc:
        raise RuntimeError('Stripe returned malformed checkout JSON') from exc
    checked = _rust_bridge.call('bill_stripe_validate_checkout_response', {'body': body}, sanitize=True, strict=False)
    return checked['session_id'], checked['url']


__all__ = ['handle_stripe_webhook', 'create_stripe_checkout']
