"""Alipay protocol admission (pure-Rust) and RSA2 signing (cryptography boundary)."""

from __future__ import annotations

import base64
from dataclasses import dataclass

from lib.billing import _rust_bridge
from lib.log import get_logger

logger = get_logger(__name__)


def _signing_content(params: dict, *, notification: bool = True) -> str:
    return str(
        _rust_bridge.call(
            'bill_alipay_signing_content',
            {'params': params, 'notification': bool(notification)},
        )
    )


def _verify_rsa2(sign_b64: str, signed_str: str, public_key_pem: str) -> bool:
    try:
        from cryptography.hazmat.primitives import hashes, serialization
        from cryptography.hazmat.primitives.asymmetric import padding
    except ImportError:
        logger.error('[Alipay] cryptography lib missing — cannot verify')
        return False
    try:
        sig = base64.b64decode(sign_b64, validate=True)
        pub = serialization.load_pem_public_key(public_key_pem.encode('utf-8'))
        pub.verify(sig, signed_str.encode('utf-8'), padding.PKCS1v15(), hashes.SHA256())
        return True
    except Exception as e:
        logger.warning('[Alipay] signature verify failed: %s', e)
        return False


def sign_page_pay(params: dict, private_key_pem: str) -> str:
    signed_str = _signing_content(params, notification=False)
    try:
        from cryptography.hazmat.primitives import hashes, serialization
        from cryptography.hazmat.primitives.asymmetric import padding
    except ImportError:
        raise RuntimeError(
            'cryptography lib required for Alipay signing — pip install cryptography'
        )
    priv = serialization.load_pem_private_key(private_key_pem.encode('utf-8'), password=None)
    sig = priv.sign(signed_str.encode('utf-8'), padding.PKCS1v15(), hashes.SHA256())
    return base64.b64encode(sig).decode('utf-8')


@dataclass(frozen=True)
class AlipayPayment:
    provider_id: str
    amount_minor: int
    app_id: str
    seller_id: str


def admit_notification(
    form: dict, *, app_id: str, seller_id: str, public_key_pem: str,
) -> AlipayPayment | None:
    if not isinstance(form, dict) or any(
        not isinstance(k, str) or not isinstance(v, str) for k, v in form.items()
    ):
        raise ValueError('notification fields must be scalar strings')
    pre = _rust_bridge.call('bill_alipay_validate_notify_pre', {'form': form})
    if not _verify_rsa2(pre['sign'], pre['signing_content'], public_key_pem):
        raise ValueError('invalid notification signature')
    post = _rust_bridge.call(
        'bill_alipay_admit_notify_post',
        {'form': form, 'app_id': app_id, 'seller_id': seller_id},
    )
    if not post.get('paid'):
        return None
    return AlipayPayment(
        post['provider_id'],
        int(post['amount_minor']),
        post['app_id'],
        post['seller_id'],
    )
