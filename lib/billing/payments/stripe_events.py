"""Stripe signature authentication and received-payment fact projection (pure-Rust HMAC-SHA256)."""

from __future__ import annotations

import base64
from dataclasses import dataclass
import time

from lib.billing import _rust_bridge


def verify_signature(
    payload: bytes, sig_header: str, secret: str, *, tolerance: int = 300,
) -> bool:
    if not (sig_header and secret):
        return False
    return bool(
        _rust_bridge.call(
            'bill_stripe_verify_signature',
            {
                'payload_b64': base64.b64encode(payload).decode('ascii'),
                'sig_header': sig_header,
                'secret': secret,
                'now_ts': int(time.time()),
                'tolerance': int(tolerance),
            },
        )
    )


@dataclass(frozen=True)
class StripePayment:
    user_id: str
    provider_id: str
    amount_minor: int
    currency: str
    payment_id: str = ''
    checkout_session_id: str = ''


def currency_code(value: object) -> str:
    return str(
        _rust_bridge.call(
            'bill_stripe_currency_code',
            {'value': value if isinstance(value, str) else None},
        )
    )


def payment_facts(event: dict) -> StripePayment | str:
    res = _rust_bridge.call(
        'bill_stripe_payment_facts',
        {'event': event},
        strict=False,
    )
    if res.get('kind') == 'note':
        return str(res['note'])
    p = res['payment']
    return StripePayment(
        p['user_id'],
        p['provider_id'],
        int(p['amount_minor']),
        p['currency'],
        p['payment_id'],
        p['checkout_session_id'],
    )
