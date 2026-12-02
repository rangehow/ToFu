"""Signed client-peer and principal identity for a trusted same-host front door (pure-Rust backed)."""
from __future__ import annotations

import os
import time
from collections.abc import Mapping

from lib._core_lib_rust_bridge import RustRpcError, call as _rust_call
from lib.api_keys._context import ALL_SCOPES, AuthContext

PEER_HEADER = 'X-Tofu-Proxy-Peer'
TIMESTAMP_HEADER = 'X-Tofu-Proxy-Peer-Ts'
PROOF_HEADER = 'X-Tofu-Proxy-Peer-Proof'

PRINCIPAL_HEADER = 'X-Tofu-Proxy-Principal'
PRINCIPAL_TIMESTAMP_HEADER = 'X-Tofu-Proxy-Principal-Ts'
PRINCIPAL_PROOF_HEADER = 'X-Tofu-Proxy-Principal-Proof'
PRINCIPAL_CLAIM_HEADERS = (
    PRINCIPAL_HEADER,
    PRINCIPAL_TIMESTAMP_HEADER,
    PRINCIPAL_PROOF_HEADER,
)

TRUST_ENV = 'TOFU_BEHIND_TRUSTED_PROXY'
MAX_SKEW_SECONDS = 60


class PrincipalClaimError(ValueError):
    """Raised when a presented proxy principal claim fails verification."""


def trusted_proxy_enabled(environ: Mapping[str, str] | None = None) -> bool:
    """Whether a trusted front door is required for this process."""
    value = (os.environ if environ is None else environ).get(TRUST_ENV, '')
    return value.strip().lower() in ('1', 'true', 'yes', 'on')


def _is_loopback_peer(addr: object) -> bool:
    val = list(addr) if isinstance(addr, tuple) else addr
    return bool(_rust_call('trusted_proxy.is_loopback_peer', {'addr': val}, sanitize=True, strict=False))


def _header_values(headers: Mapping[str, str], name: str) -> list[str]:
    getlist = getattr(headers, 'getlist', None)
    if callable(getlist):
        values = list(getlist(name))
        if values:
            return [str(v or '') for v in values]
    if name in headers:
        return [str(headers[name] or '')]
    lower = name.lower()
    if lower in headers:
        return [str(headers[lower] or '')]
    return [str(value or '') for key, value in headers.items() if str(key).lower() == lower]


def _ctx_payload(context: AuthContext) -> dict:
    return {
        'account_user_id': context.account_user_id,
        'key_id': context.key_id,
        'name': context.name,
        'owner_user_id': context.owner_user_id,
        'rate_limit_rpm': int(context.rate_limit_rpm),
        'rate_limit_tpd': int(context.rate_limit_tpd),
        'scopes': sorted(context.scopes),
        'tenant_id': context.tenant_id,
        'via_open_mode': bool(context.via_open_mode),
    }


def sign(secret: str, peer: str, timestamp: int) -> str:
    """The hex HMAC a trusted front door presents for one request."""
    return str(
        _rust_call(
            'trusted_proxy.sign',
            {'secret': str(secret), 'peer': str(peer), 'timestamp': int(timestamp)},
            sanitize=True,
            strict=False,
        )
    )


def claimed_peer(
    headers: Mapping[str, str],
    secret: str,
    *,
    now: float | None = None,
) -> str | None:
    """Return the signed peer claim, or ``None`` when it is absent/invalid."""
    if not secret:
        return None
    clock = time.time() if now is None else float(now)
    return _rust_call(
        'trusted_proxy.claimed_peer',
        {
            'peer_vals': _header_values(headers, PEER_HEADER),
            'ts_vals': _header_values(headers, TIMESTAMP_HEADER),
            'proof_vals': _header_values(headers, PROOF_HEADER),
            'secret': str(secret),
            'now': clock,
        },
        sanitize=True,
        strict=False,
    )


def effective_peer(
    direct_peer: str,
    headers: Mapping[str, str],
    secret: str,
    *,
    required: bool | None = None,
    now: float | None = None,
) -> str:
    """The peer auth policy may trust for this request."""
    if required is None:
        required = trusted_proxy_enabled()
    if not required:
        return direct_peer
    return claimed_peer(headers, secret, now=now) or ''


def canonical_principal_json(context: AuthContext) -> str:
    """Canonical compact UTF-8 JSON for one :class:`AuthContext`."""
    return str(
        _rust_call(
            'trusted_proxy.canonical_principal_json',
            {'payload': _ctx_payload(context)},
            sanitize=True,
            strict=False,
        )
    )


def encode_principal(context: AuthContext) -> str:
    """Unpadded URL-safe Base64 (RFC 4648 §5) of :func:`canonical_principal_json`."""
    return str(
        _rust_call(
            'trusted_proxy.encode_principal',
            {'payload': _ctx_payload(context)},
            sanitize=True,
            strict=False,
        )
    )


def sign_principal(secret: str, encoded_principal: str, timestamp: int) -> str:
    """Hex HMAC-SHA256 matching Rust's ``proxy_identity::principal_proof``."""
    return str(
        _rust_call(
            'trusted_proxy.sign_principal',
            {
                'secret': str(secret),
                'encoded_principal': str(encoded_principal),
                'timestamp': int(timestamp),
            },
            sanitize=True,
            strict=False,
        )
    )


def signed_principal_headers(
    secret: str,
    context: AuthContext,
    timestamp: int,
) -> dict[str, str]:
    """Build the three signed principal claim headers for one request."""
    encoded = encode_principal(context)
    stamp = int(timestamp)
    return {
        PRINCIPAL_HEADER: encoded,
        PRINCIPAL_TIMESTAMP_HEADER: str(stamp),
        PRINCIPAL_PROOF_HEADER: sign_principal(secret, encoded, stamp),
    }


def has_principal_claim(headers: Mapping[str, str]) -> bool:
    """Whether any proxy principal claim header is present on the request."""
    return any(bool(_header_values(headers, name)) for name in PRINCIPAL_CLAIM_HEADERS)


def verify_principal_claim(
    headers: Mapping[str, str],
    secret: str,
    *,
    now: float | None = None,
) -> AuthContext | None:
    """Verify signed principal claim headers."""
    if not has_principal_claim(headers):
        return None
    clock = time.time() if now is None else float(now)
    try:
        doc = _rust_call(
            'trusted_proxy.verify_principal_claim',
            {
                'encoded_vals': _header_values(headers, PRINCIPAL_HEADER),
                'ts_vals': _header_values(headers, PRINCIPAL_TIMESTAMP_HEADER),
                'proof_vals': _header_values(headers, PRINCIPAL_PROOF_HEADER),
                'secret': str(secret or ''),
                'now': clock,
                'allowed_scopes': sorted(ALL_SCOPES),
            },
            sanitize=True,
            strict=False,
        )
    except (RustRpcError, ValueError) as exc:
        raise PrincipalClaimError(getattr(exc, 'message', None) or str(exc)) from None
    if doc is None:
        return None
    try:
        return AuthContext(
            key_id=doc['key_id'],
            name=doc['name'],
            scopes=frozenset(doc['scopes']),
            rate_limit_rpm=doc['rate_limit_rpm'],
            rate_limit_tpd=doc['rate_limit_tpd'],
            via_open_mode=doc['via_open_mode'],
            owner_user_id=doc['owner_user_id'],
            account_user_id=doc['account_user_id'],
            tenant_id=doc['tenant_id'],
        )
    except (TypeError, ValueError) as exc:
        raise PrincipalClaimError(f'principal AuthContext validation failed: {exc}') from exc


def claimed_principal(
    headers: Mapping[str, str],
    secret: str,
    *,
    now: float | None = None,
) -> AuthContext | None:
    """Return the verified signed principal claim, or ``None`` when absent/invalid."""
    try:
        return verify_principal_claim(headers, secret, now=now)
    except PrincipalClaimError:
        return None


def effective_principal(
    direct_peer: object,
    headers: Mapping[str, str],
    secret: str,
    *,
    required: bool | None = None,
    now: float | None = None,
) -> AuthContext | None:
    """Resolve the trusted front-door principal for this request, if any."""
    if required is None:
        required = trusted_proxy_enabled()
    if not required:
        return None
    if not has_principal_claim(headers):
        return None
    if not _is_loopback_peer(direct_peer):
        raise PrincipalClaimError('principal claim rejected from non-loopback peer')
    return verify_principal_claim(headers, secret, now=now)


__all__ = [
    'MAX_SKEW_SECONDS', 'PEER_HEADER', 'PRINCIPAL_CLAIM_HEADERS', 'PRINCIPAL_HEADER',
    'PRINCIPAL_PROOF_HEADER', 'PRINCIPAL_TIMESTAMP_HEADER', 'PROOF_HEADER',
    'PrincipalClaimError', 'TIMESTAMP_HEADER', 'TRUST_ENV',
    'canonical_principal_json', 'claimed_peer', 'claimed_principal',
    'effective_peer', 'effective_principal', 'encode_principal',
    'has_principal_claim', 'sign', 'sign_principal', 'signed_principal_headers',
    'trusted_proxy_enabled', 'verify_principal_claim',
]
