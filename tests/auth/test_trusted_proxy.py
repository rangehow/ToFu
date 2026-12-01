"""The signed front-door peer claim fails closed and preserves direct mode."""
from __future__ import annotations

import base64
import hashlib
import hmac
import json

import pytest
from werkzeug.datastructures import Headers

from lib import trusted_proxy
from lib.api_keys._context import AuthContext

pytestmark = pytest.mark.unit

SECRET = 'front-door-secret'
NOW = 1_800_000_000.0

# Exact vectors emitted by Rust `proxy_identity::signed_principal_headers`
# (pinned in `packages/tofu-front-rs/host/src/proxy_identity.rs`).
RUST_ASCII_PRINCIPAL_HEADERS = {
    'x-tofu-proxy-principal': (
        'eyJhY2NvdW50X3VzZXJfaWQiOiJhY2N0LTciLCJrZXlfaWQiOiJrZXktMSIs'
        'Im5hbWUiOiJPd25lciBLZXkiLCJvd25lcl91c2VyX2lkIjo3LCJyYXRlX2xp'
        'bWl0X3JwbSI6NjAsInJhdGVfbGltaXRfdHBkIjoxMDAwMCwic2NvcGVzIjpb'
        'ImNoYXQiLCJ1c2FnZSJdLCJ0ZW5hbnRfaWQiOiJ0ZW5hbnQtYSIsInZpYV9v'
        'cGVuX21vZGUiOmZhbHNlfQ'
    ),
    'x-tofu-proxy-principal-ts': '1800000000',
    'x-tofu-proxy-principal-proof': (
        '73db2050b23d5fe6cce2ff20d9ae9b49a157efef104002b88a4d087712d3e123'
    ),
}

RUST_UNICODE_PRINCIPAL_HEADERS = {
    'x-tofu-proxy-principal': (
        'eyJhY2NvdW50X3VzZXJfaWQiOiIiLCJrZXlfaWQiOiJrZXktemgiLCJuYW1l'
        'Ijoi5rWL6K-V5a-G6ZKlIiwib3duZXJfdXNlcl9pZCI6MSwicmF0ZV9saW1p'
        'dF9ycG0iOjAsInJhdGVfbGltaXRfdHBkIjowLCJzY29wZXMiOlsiYWRtaW4i'
        'XSwidGVuYW50X2lkIjpudWxsLCJ2aWFfb3Blbl9tb2RlIjpmYWxzZX0'
    ),
    'x-tofu-proxy-principal-ts': '1800000000',
    'x-tofu-proxy-principal-proof': (
        '4a5fdf694d0a9c406fcfbf308a3374fe03c2f69615f152df0b8bba9a80189b23'
    ),
}


def headers(peer='203.0.113.9', timestamp=int(NOW), secret=SECRET, proof=None):
    return {
        trusted_proxy.PEER_HEADER: peer,
        trusted_proxy.TIMESTAMP_HEADER: str(timestamp),
        trusted_proxy.PROOF_HEADER: proof if proof is not None else trusted_proxy.sign(
            secret, peer, timestamp),
    }


def test_valid_claim_and_tampering_are_distinguishable():
    claimed = headers()
    assert trusted_proxy.claimed_peer(claimed, SECRET, now=NOW) == '203.0.113.9'
    assert trusted_proxy.claimed_peer(claimed, 'other-secret', now=NOW) is None
    tampered = dict(claimed)
    tampered[trusted_proxy.PEER_HEADER] = '198.51.100.7'
    assert trusted_proxy.claimed_peer(tampered, SECRET, now=NOW) is None


@pytest.mark.parametrize('fields', [
    {},
    {trusted_proxy.PEER_HEADER: '203.0.113.9'},
    {trusted_proxy.PEER_HEADER: '203.0.113.9',
     trusted_proxy.TIMESTAMP_HEADER: 'not-a-number',
     trusted_proxy.PROOF_HEADER: 'x'},
])
def test_missing_or_malformed_claims_are_absent(fields):
    assert trusted_proxy.claimed_peer(fields, SECRET, now=NOW) is None


def test_stale_or_future_claims_fail():
    stale = headers(timestamp=int(NOW) - trusted_proxy.MAX_SKEW_SECONDS - 1)
    future = headers(timestamp=int(NOW) + trusted_proxy.MAX_SKEW_SECONDS + 1)
    assert trusted_proxy.claimed_peer(stale, SECRET, now=NOW) is None
    assert trusted_proxy.claimed_peer(future, SECRET, now=NOW) is None
    edge = headers(timestamp=int(NOW) - trusted_proxy.MAX_SKEW_SECONDS)
    assert trusted_proxy.claimed_peer(edge, SECRET, now=NOW) == '203.0.113.9'


def test_effective_peer_keeps_direct_mode_and_fails_closed_when_required():
    direct = '127.0.0.1'
    valid = headers()
    assert trusted_proxy.effective_peer(
        direct, valid, SECRET, required=False, now=NOW) == direct
    assert trusted_proxy.effective_peer(
        direct, valid, SECRET, required=True, now=NOW) == '203.0.113.9'
    assert trusted_proxy.effective_peer(
        direct, {}, SECRET, required=True, now=NOW) == ''
    assert trusted_proxy.effective_peer(
        direct, headers(proof='0' * 64), SECRET, required=True, now=NOW) == ''


def test_trusted_proxy_enabled_spellings():
    for value in ('1', 'true', ' YES ', 'On'):
        assert trusted_proxy.trusted_proxy_enabled({trusted_proxy.TRUST_ENV: value})
    for value in ('', '0', 'no', 'enabled'):
        assert not trusted_proxy.trusted_proxy_enabled({trusted_proxy.TRUST_ENV: value})


def test_signature_is_hex_hmac_sha256_of_peer_and_timestamp():
    expected = hmac.new(
        SECRET.encode(), b'203.0.113.9|1800000000', hashlib.sha256).hexdigest()
    assert trusted_proxy.sign(SECRET, '203.0.113.9', 1_800_000_000) == expected


def _sample_principal() -> AuthContext:
    return AuthContext(
        key_id='key-1',
        name='Owner Key',
        scopes=frozenset({'usage', 'chat'}),
        rate_limit_rpm=60,
        rate_limit_tpd=10_000,
        via_open_mode=False,
        owner_user_id=7,
        account_user_id='acct-7',
        tenant_id='tenant-a',
    )


def _sign_raw_payload(payload: object, *, secret: str = SECRET, timestamp: int = int(NOW)) -> dict[str, str]:
    raw = json.dumps(payload, sort_keys=True, separators=(',', ':'), ensure_ascii=False).encode('utf-8')
    encoded = base64.urlsafe_b64encode(raw).rstrip(b'=').decode('ascii')
    return {
        trusted_proxy.PRINCIPAL_HEADER: encoded,
        trusted_proxy.PRINCIPAL_TIMESTAMP_HEADER: str(timestamp),
        trusted_proxy.PRINCIPAL_PROOF_HEADER: trusted_proxy.sign_principal(secret, encoded, timestamp),
    }


def test_cross_language_rust_signed_principal_vectors_are_accepted():
    expected_ascii = _sample_principal()
    assert trusted_proxy.encode_principal(expected_ascii) == (
        RUST_ASCII_PRINCIPAL_HEADERS['x-tofu-proxy-principal']
    )
    assert trusted_proxy.sign_principal(
        SECRET,
        RUST_ASCII_PRINCIPAL_HEADERS['x-tofu-proxy-principal'],
        int(NOW),
    ) == RUST_ASCII_PRINCIPAL_HEADERS['x-tofu-proxy-principal-proof']

    verified = trusted_proxy.effective_principal(
        '127.0.0.1',
        RUST_ASCII_PRINCIPAL_HEADERS,
        SECRET,
        required=True,
        now=NOW,
    )
    assert verified == expected_ascii

    expected_unicode = AuthContext(
        key_id='key-zh',
        name='测试密钥',
        scopes=frozenset({'admin'}),
        rate_limit_rpm=0,
        rate_limit_tpd=0,
        via_open_mode=False,
        owner_user_id=1,
        account_user_id='',
        tenant_id=None,
    )
    assert trusted_proxy.encode_principal(expected_unicode) == (
        RUST_UNICODE_PRINCIPAL_HEADERS['x-tofu-proxy-principal']
    )
    verified_unicode = trusted_proxy.effective_principal(
        '::1',
        RUST_UNICODE_PRINCIPAL_HEADERS,
        SECRET,
        required=True,
        now=NOW,
    )
    assert verified_unicode == expected_unicode


def test_principal_claim_expiry_skew_tampering_and_domain_separation():
    ctx = _sample_principal()
    valid = trusted_proxy.signed_principal_headers(SECRET, ctx, int(NOW))
    assert trusted_proxy.claimed_principal(valid, SECRET, now=NOW) == ctx

    # Exact skew boundary is accepted; 1 second outside fails closed.
    past_edge = trusted_proxy.signed_principal_headers(
        SECRET, ctx, int(NOW) - trusted_proxy.MAX_SKEW_SECONDS)
    future_edge = trusted_proxy.signed_principal_headers(
        SECRET, ctx, int(NOW) + trusted_proxy.MAX_SKEW_SECONDS)
    assert trusted_proxy.verify_principal_claim(past_edge, SECRET, now=NOW) == ctx
    assert trusted_proxy.verify_principal_claim(future_edge, SECRET, now=NOW) == ctx

    stale = trusted_proxy.signed_principal_headers(
        SECRET, ctx, int(NOW) - trusted_proxy.MAX_SKEW_SECONDS - 1)
    future = trusted_proxy.signed_principal_headers(
        SECRET, ctx, int(NOW) + trusted_proxy.MAX_SKEW_SECONDS + 1)
    for expired in (stale, future):
        with pytest.raises(trusted_proxy.PrincipalClaimError):
            trusted_proxy.verify_principal_claim(expired, SECRET, now=NOW)
        assert trusted_proxy.claimed_principal(expired, SECRET, now=NOW) is None

    # Wrong secret, empty secret, tampered payload, tampered timestamp, bad proof.
    with pytest.raises(trusted_proxy.PrincipalClaimError):
        trusted_proxy.verify_principal_claim(valid, 'wrong-secret', now=NOW)
    with pytest.raises(trusted_proxy.PrincipalClaimError):
        trusted_proxy.verify_principal_claim(valid, '', now=NOW)

    tampered_payload = dict(valid)
    tampered_payload[trusted_proxy.PRINCIPAL_HEADER] = trusted_proxy.encode_principal(
        AuthContext(key_id='key-1', scopes=frozenset({'admin'}), owner_user_id=7))
    with pytest.raises(trusted_proxy.PrincipalClaimError):
        trusted_proxy.verify_principal_claim(tampered_payload, SECRET, now=NOW)

    tampered_ts = dict(valid)
    tampered_ts[trusted_proxy.PRINCIPAL_TIMESTAMP_HEADER] = str(int(NOW) + 1)
    with pytest.raises(trusted_proxy.PrincipalClaimError):
        trusted_proxy.verify_principal_claim(tampered_ts, SECRET, now=NOW)

    # Domain separation: peer-style HMAC over encoded principal must be rejected.
    peer_signed = dict(valid)
    peer_signed[trusted_proxy.PRINCIPAL_PROOF_HEADER] = trusted_proxy.sign(
        SECRET, valid[trusted_proxy.PRINCIPAL_HEADER], int(NOW))
    with pytest.raises(trusted_proxy.PrincipalClaimError):
        trusted_proxy.verify_principal_claim(peer_signed, SECRET, now=NOW)


@pytest.mark.parametrize('malformed_headers', [
    {trusted_proxy.PRINCIPAL_HEADER: ''},
    {trusted_proxy.PRINCIPAL_HEADER: RUST_ASCII_PRINCIPAL_HEADERS['x-tofu-proxy-principal']},
    {
        trusted_proxy.PRINCIPAL_HEADER: RUST_ASCII_PRINCIPAL_HEADERS['x-tofu-proxy-principal'],
        trusted_proxy.PRINCIPAL_TIMESTAMP_HEADER: '1800000000',
    },
    {
        trusted_proxy.PRINCIPAL_HEADER: RUST_ASCII_PRINCIPAL_HEADERS['x-tofu-proxy-principal'],
        trusted_proxy.PRINCIPAL_TIMESTAMP_HEADER: 'not-an-int',
        trusted_proxy.PRINCIPAL_PROOF_HEADER: '0' * 64,
    },
    {
        trusted_proxy.PRINCIPAL_HEADER: RUST_ASCII_PRINCIPAL_HEADERS['x-tofu-proxy-principal'],
        trusted_proxy.PRINCIPAL_TIMESTAMP_HEADER: '1800000000',
        trusted_proxy.PRINCIPAL_PROOF_HEADER: 'NOT-HEX',
    },
])
def test_partial_or_malformed_principal_headers_fail_closed(malformed_headers):
    assert trusted_proxy.has_principal_claim(malformed_headers) is True
    with pytest.raises(trusted_proxy.PrincipalClaimError):
        trusted_proxy.verify_principal_claim(malformed_headers, SECRET, now=NOW)


def test_duplicate_principal_headers_fail_closed():
    valid = trusted_proxy.signed_principal_headers(SECRET, _sample_principal(), int(NOW))
    headers_obj = Headers(list(valid.items()))
    headers_obj.add(trusted_proxy.PRINCIPAL_HEADER, valid[trusted_proxy.PRINCIPAL_HEADER])
    with pytest.raises(trusted_proxy.PrincipalClaimError):
        trusted_proxy.verify_principal_claim(headers_obj, SECRET, now=NOW)


@pytest.mark.parametrize('bad_payload', [
    {'key_id': 'k'},  # missing fields
    {
        'account_user_id': '', 'key_id': 'k', 'name': 'n', 'owner_user_id': 1,
        'rate_limit_rpm': 0, 'rate_limit_tpd': 0, 'scopes': ['usage'],
        'tenant_id': None, 'via_open_mode': False, 'extra': 1,
    },
    {
        'account_user_id': '', 'key_id': 'k', 'name': 'n', 'owner_user_id': True,
        'rate_limit_rpm': 0, 'rate_limit_tpd': 0, 'scopes': ['usage'],
        'tenant_id': None, 'via_open_mode': False,
    },
    {
        'account_user_id': '', 'key_id': 'k', 'name': 'n', 'owner_user_id': 0,
        'rate_limit_rpm': 0, 'rate_limit_tpd': 0, 'scopes': ['usage'],
        'tenant_id': None, 'via_open_mode': False,
    },
    {
        'account_user_id': '', 'key_id': 'k', 'name': 'n', 'owner_user_id': 1,
        'rate_limit_rpm': -1, 'rate_limit_tpd': 0, 'scopes': ['usage'],
        'tenant_id': None, 'via_open_mode': False,
    },
    {
        'account_user_id': '', 'key_id': 'k', 'name': 'n', 'owner_user_id': 1,
        'rate_limit_rpm': 0, 'rate_limit_tpd': 0, 'scopes': ['unknown:scope'],
        'tenant_id': None, 'via_open_mode': False,
    },
    {
        'account_user_id': 'acct-without-owner', 'key_id': 'k', 'name': 'n',
        'owner_user_id': None, 'rate_limit_rpm': 0, 'rate_limit_tpd': 0,
        'scopes': ['usage'], 'tenant_id': None, 'via_open_mode': False,
    },
    {
        'account_user_id': '', 'key_id': 'k', 'name': 'n', 'owner_user_id': 1,
        'rate_limit_rpm': 0, 'rate_limit_tpd': 0, 'scopes': ['usage'],
        'tenant_id': None, 'via_open_mode': 'false',
    },
])
def test_signed_but_schema_invalid_principal_payloads_fail_closed(bad_payload):
    signed = _sign_raw_payload(bad_payload)
    with pytest.raises(trusted_proxy.PrincipalClaimError):
        trusted_proxy.verify_principal_claim(signed, SECRET, now=NOW)


def test_effective_principal_respects_direct_mode_absent_headers_and_loopback_fence():
    # Direct mode never adopts principal headers, even when validly signed.
    assert trusted_proxy.effective_principal(
        '127.0.0.1', RUST_ASCII_PRINCIPAL_HEADERS, SECRET, required=False, now=NOW) is None
    # Absent headers behind trusted proxy return None (fall back to normal validation).
    assert trusted_proxy.effective_principal(
        '127.0.0.1', {}, SECRET, required=True, now=NOW) is None
    # Non-loopback direct socket peer is refused fail-closed.
    with pytest.raises(trusted_proxy.PrincipalClaimError):
        trusted_proxy.effective_principal(
            '203.0.113.9', RUST_ASCII_PRINCIPAL_HEADERS, SECRET, required=True, now=NOW)
    with pytest.raises(trusted_proxy.PrincipalClaimError):
        trusted_proxy.effective_principal(
            '', RUST_ASCII_PRINCIPAL_HEADERS, SECRET, required=True, now=NOW)
