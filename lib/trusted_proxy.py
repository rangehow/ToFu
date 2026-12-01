"""Signed client-peer and principal identity for a trusted same-host front door.

The HTTP auth gate deliberately trusts only the direct socket peer, not
``X-Forwarded-For`` (see ``routes/api_v1/auth.py:_remote_is_loopback``). A
front door on loopback would therefore make every remote client look like a
local admin in open mode. This module is the shared primitive that lets a
trusted front door carry the real peer and a storage-validated principal
without becoming an open proxy:

* the front door signs ``peer|timestamp`` with the application secret;
* when the front door also validates a credential against storage, it signs
  ``principal|<base64url(canonical_json)>|timestamp`` with the same secret;
* the application accepts a claim only when the direct peer is loopback,
  the timestamp is within :data:`MAX_SKEW_SECONDS`, and the HMAC matches;
* otherwise it fails closed — a missing/invalid peer claim yields an empty
  peer, and an invalid/expired/tampered/malformed principal claim raises
  :class:`PrincipalClaimError`.

Enabling the requirement is a deployment policy, not a tuning knob:
``TOFU_BEHIND_TRUSTED_PROXY=1`` makes a missing or invalid claim fail closed.
The front door sets the signed headers only when ``TOFU_FRONT_PROXY_SECRET`` is
configured. Python remains the verifier; the Rust host is the signer.

Entry points: :func:`effective_peer`, :func:`claimed_peer`, :func:`sign`,
:func:`effective_principal`, :func:`claimed_principal`,
:func:`verify_principal_claim`, :func:`signed_principal_headers`,
:func:`sign_principal`, :func:`encode_principal`,
:func:`canonical_principal_json`.
"""
from __future__ import annotations

import base64
import binascii
import hashlib
import hmac
import ipaddress
import json
import os
import re
import time
from collections.abc import Mapping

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

_INT_RE = re.compile(r'^-?[0-9]+$')
_HEX64_RE = re.compile(r'^[0-9a-f]{64}$')
_BASE64URL_RE = re.compile(r'^[A-Za-z0-9_-]+$')
_PRINCIPAL_FIELDS = frozenset({
    'account_user_id',
    'key_id',
    'name',
    'owner_user_id',
    'rate_limit_rpm',
    'rate_limit_tpd',
    'scopes',
    'tenant_id',
    'via_open_mode',
})


class PrincipalClaimError(ValueError):
    """Raised when a presented proxy principal claim fails verification."""


def trusted_proxy_enabled(environ: Mapping[str, str] | None = None) -> bool:
    """Whether a trusted front door is required for this process."""
    value = (os.environ if environ is None else environ).get(TRUST_ENV, '')
    return value.strip().lower() in ('1', 'true', 'yes', 'on')


def _is_loopback_peer(addr: object) -> bool:
    if isinstance(addr, (tuple, list)):
        addr = addr[0] if addr else ''
    text = str(addr or '').strip()
    if not text:
        return False
    if text == '<local>':
        return True
    text = text.split('%', 1)[0]
    try:
        ip = ipaddress.ip_address(text)
    except ValueError:
        return False
    if ip.is_loopback:
        return True
    mapped = getattr(ip, 'ipv4_mapped', None)
    return bool(mapped and mapped.is_loopback)


def _header_values(headers: Mapping[str, str], name: str) -> list[str]:
    """Return every value present for *name*, matching header names case-insensitively."""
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
    matched = [
        str(value or '')
        for key, value in headers.items()
        if str(key).lower() == lower
    ]
    return matched


def _single_header(headers: Mapping[str, str], name: str) -> str:
    values = _header_values(headers, name)
    if len(values) != 1:
        return ''
    return values[0].strip()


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
    peer = _single_header(headers, PEER_HEADER)
    timestamp_text = _single_header(headers, TIMESTAMP_HEADER)
    proof = _single_header(headers, PROOF_HEADER)
    if not peer or not timestamp_text or not proof:
        return None
    if not _INT_RE.fullmatch(timestamp_text):
        return None
    timestamp = int(timestamp_text)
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


def canonical_principal_json(context: AuthContext) -> str:
    """Canonical compact UTF-8 JSON for one :class:`AuthContext`.

    Byte-identical to Rust's ``proxy_identity::canonical_principal_json``.
    """
    payload = {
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
    return json.dumps(
        payload,
        sort_keys=True,
        separators=(',', ':'),
        ensure_ascii=False,
    )


def encode_principal(context: AuthContext) -> str:
    """Unpadded URL-safe Base64 (RFC 4648 §5) of :func:`canonical_principal_json`."""
    raw = canonical_principal_json(context).encode('utf-8')
    return base64.urlsafe_b64encode(raw).rstrip(b'=').decode('ascii')


def sign_principal(secret: str, encoded_principal: str, timestamp: int) -> str:
    """Hex HMAC-SHA256 matching Rust's ``proxy_identity::principal_proof``."""
    message = f'principal|{encoded_principal}|{int(timestamp)}'.encode('utf-8')
    return hmac.new(secret.encode('utf-8'), message, hashlib.sha256).hexdigest()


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


def _decode_principal_payload(encoded: str) -> AuthContext:
    if not _BASE64URL_RE.fullmatch(encoded) or len(encoded) % 4 == 1:
        raise PrincipalClaimError('malformed principal base64url encoding')
    padded = encoded + ('=' * ((4 - len(encoded) % 4) % 4))
    try:
        raw = base64.urlsafe_b64decode(padded.encode('ascii'))
    except (ValueError, binascii.Error) as exc:
        raise PrincipalClaimError('invalid principal base64url bytes') from exc
    if base64.urlsafe_b64encode(raw).rstrip(b'=').decode('ascii') != encoded:
        raise PrincipalClaimError('non-canonical principal base64url encoding')
    try:
        document = json.loads(raw.decode('utf-8'))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise PrincipalClaimError('invalid principal JSON payload') from exc
    if not isinstance(document, dict) or set(document.keys()) != _PRINCIPAL_FIELDS:
        raise PrincipalClaimError('principal payload fields do not match schema')

    key_id = document['key_id']
    name = document['name']
    account_user_id = document['account_user_id']
    tenant_id = document['tenant_id']
    owner_user_id = document['owner_user_id']
    rate_limit_rpm = document['rate_limit_rpm']
    rate_limit_tpd = document['rate_limit_tpd']
    via_open_mode = document['via_open_mode']
    scopes = document['scopes']

    if type(key_id) is not str or type(name) is not str or type(account_user_id) is not str:
        raise PrincipalClaimError('principal text field has invalid type')
    if tenant_id is not None and type(tenant_id) is not str:
        raise PrincipalClaimError('principal tenant_id has invalid type')
    if owner_user_id is not None and (type(owner_user_id) is not int or owner_user_id <= 0):
        raise PrincipalClaimError('principal owner_user_id must be a positive integer or null')
    if type(rate_limit_rpm) is not int or rate_limit_rpm < 0:
        raise PrincipalClaimError('principal rate_limit_rpm must be a non-negative integer')
    if type(rate_limit_tpd) is not int or rate_limit_tpd < 0:
        raise PrincipalClaimError('principal rate_limit_tpd must be a non-negative integer')
    if type(via_open_mode) is not bool:
        raise PrincipalClaimError('principal via_open_mode must be a boolean')
    if type(scopes) is not list:
        raise PrincipalClaimError('principal scopes must be a list')
    validated_scopes: set[str] = set()
    for scope in scopes:
        if type(scope) is not str or scope != scope.strip() or scope not in ALL_SCOPES:
            raise PrincipalClaimError('principal scope is invalid or unknown')
        validated_scopes.add(scope)

    try:
        return AuthContext(
            key_id=key_id,
            name=name,
            scopes=frozenset(validated_scopes),
            rate_limit_rpm=rate_limit_rpm,
            rate_limit_tpd=rate_limit_tpd,
            via_open_mode=via_open_mode,
            owner_user_id=owner_user_id,
            account_user_id=account_user_id,
            tenant_id=tenant_id,
        )
    except (TypeError, ValueError) as exc:
        raise PrincipalClaimError(f'principal AuthContext validation failed: {exc}') from exc


def verify_principal_claim(
    headers: Mapping[str, str],
    secret: str,
    *,
    now: float | None = None,
) -> AuthContext | None:
    """Verify signed principal claim headers.

    Returns ``None`` when no principal claim header is present. When any
    principal claim header is present, verifies secret, completeness,
    duplicate-header absence, HMAC-SHA256 signature, timestamp freshness, and
    payload schema, raising :class:`PrincipalClaimError` on any violation.
    """
    if not has_principal_claim(headers):
        return None
    if not secret:
        raise PrincipalClaimError('proxy secret is not configured')

    encoded_values = _header_values(headers, PRINCIPAL_HEADER)
    ts_values = _header_values(headers, PRINCIPAL_TIMESTAMP_HEADER)
    proof_values = _header_values(headers, PRINCIPAL_PROOF_HEADER)
    if len(encoded_values) > 1 or len(ts_values) > 1 or len(proof_values) > 1:
        raise PrincipalClaimError('duplicate principal claim header')
    encoded = encoded_values[0].strip() if encoded_values else ''
    timestamp_text = ts_values[0].strip() if ts_values else ''
    proof = proof_values[0].strip() if proof_values else ''
    if not encoded or not timestamp_text or not proof:
        raise PrincipalClaimError('incomplete principal claim headers')
    if not _INT_RE.fullmatch(timestamp_text):
        raise PrincipalClaimError('principal claim timestamp is not an integer')
    timestamp = int(timestamp_text)
    if not _HEX64_RE.fullmatch(proof):
        raise PrincipalClaimError('principal claim proof is malformed')

    expected = sign_principal(secret, encoded, timestamp)
    if not hmac.compare_digest(expected, proof):
        raise PrincipalClaimError('principal claim signature mismatch')

    clock = time.time() if now is None else now
    if abs(clock - timestamp) > MAX_SKEW_SECONDS:
        raise PrincipalClaimError('principal claim timestamp outside skew window')

    return _decode_principal_payload(encoded)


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
    """Resolve the trusted front-door principal for this request, if any.

    * Direct mode (``required=False``): always returns ``None`` — client
      principal headers are never trusted.
    * Trusted-proxy mode (``required=True``) with no principal headers: returns
      ``None`` so Python falls back to its own storage-backed credential check.
    * Trusted-proxy mode with any principal header present: requires a loopback
      direct socket peer and a fresh, valid HMAC-signed claim, raising
      :class:`PrincipalClaimError` on any violation (fail closed).
    """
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
    'MAX_SKEW_SECONDS',
    'PEER_HEADER',
    'PRINCIPAL_CLAIM_HEADERS',
    'PRINCIPAL_HEADER',
    'PRINCIPAL_PROOF_HEADER',
    'PRINCIPAL_TIMESTAMP_HEADER',
    'PROOF_HEADER',
    'PrincipalClaimError',
    'TIMESTAMP_HEADER',
    'TRUST_ENV',
    'canonical_principal_json',
    'claimed_peer',
    'claimed_principal',
    'effective_peer',
    'effective_principal',
    'encode_principal',
    'has_principal_claim',
    'sign',
    'sign_principal',
    'signed_principal_headers',
    'trusted_proxy_enabled',
    'verify_principal_claim',
]
