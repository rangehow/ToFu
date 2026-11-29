"""Signed client-peer identity for a trusted same-host front door.

The HTTP auth gate deliberately trusts only the direct socket peer, not
``X-Forwarded-For`` (see ``routes/api_v1/auth.py:_remote_is_loopback``). A
front door on loopback would therefore make every remote client look like a
local admin in open mode. This module is the shared primitive that lets a
trusted front door carry the real peer without becoming an open proxy:

* the front door signs ``peer|timestamp`` with the application secret;
* the application accepts the claim only when the direct peer is loopback,
  the timestamp is within :data:`MAX_SKEW_SECONDS`, and the HMAC matches;
* otherwise the effective peer is empty (fail closed), never the loopback
  socket peer.

Enabling the requirement is a deployment policy, not a tuning knob:
``TOFU_BEHIND_TRUSTED_PROXY=1`` makes a missing or invalid claim fail closed.
The front door sets the three headers only when ``TOFU_FRONT_PROXY_SECRET`` is
configured. Python remains the verifier; the Rust host is the signer.

Entry points: :func:`effective_peer`, :func:`claimed_peer`, :func:`sign`.
"""
from __future__ import annotations

import hashlib
import hmac
import os
import time
from collections.abc import Mapping

PEER_HEADER = 'X-Tofu-Proxy-Peer'
TIMESTAMP_HEADER = 'X-Tofu-Proxy-Peer-Ts'
PROOF_HEADER = 'X-Tofu-Proxy-Peer-Proof'
TRUST_ENV = 'TOFU_BEHIND_TRUSTED_PROXY'
MAX_SKEW_SECONDS = 60


def trusted_proxy_enabled(environ: Mapping[str, str] | None = None) -> bool:
    """Whether a trusted front door is required for this process."""
    value = (os.environ if environ is None else environ).get(TRUST_ENV, '')
    return value.strip().lower() in ('1', 'true', 'yes', 'on')


def sign(secret: str, peer: str, timestamp: int) -> str:
    """The hex HMAC a trusted front door presents for one request."""
    message = f'{peer}|{int(timestamp)}'.encode('utf-8')
    return hmac.new(secret.encode('utf-8'), message, hashlib.sha256).hexdigest()


def claimed_peer(
    headers: Mapping[str, str],
    secret: str,
    *,
    now: float | None = None,
) -> str | None:
    """Return the signed peer claim, or ``None`` when it is absent/invalid."""
    if not secret:
        return None
    peer = str(headers.get(PEER_HEADER) or '').strip()
    timestamp_text = str(headers.get(TIMESTAMP_HEADER) or '').strip()
    proof = str(headers.get(PROOF_HEADER) or '').strip()
    if not peer or not timestamp_text or not proof:
        return None
    try:
        timestamp = int(timestamp_text)
    except ValueError:
        return None
    clock = time.time() if now is None else now
    if abs(clock - timestamp) > MAX_SKEW_SECONDS:
        return None
    expected = sign(secret, peer, timestamp)
    if not hmac.compare_digest(expected, proof):
        return None
    return peer


def effective_peer(
    direct_peer: str,
    headers: Mapping[str, str],
    secret: str,
    *,
    required: bool | None = None,
    now: float | None = None,
) -> str:
    """The peer auth policy may trust for this request.

    Without the trusted-proxy policy the direct socket peer is returned
    unchanged, preserving every existing deployment. With it enabled, only a
    valid signed claim is returned; a missing/invalid claim becomes an empty
    string so loopback checks fail closed.
    """
    if required is None:
        required = trusted_proxy_enabled()
    if not required:
        return direct_peer
    return claimed_peer(headers, secret, now=now) or ''


__all__ = [
    'MAX_SKEW_SECONDS',
    'PEER_HEADER',
    'PROOF_HEADER',
    'TIMESTAMP_HEADER',
    'TRUST_ENV',
    'claimed_peer',
    'effective_peer',
    'sign',
    'trusted_proxy_enabled',
]
