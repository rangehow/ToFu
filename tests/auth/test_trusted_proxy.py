"""The signed front-door peer claim fails closed and preserves direct mode."""
from __future__ import annotations

import hashlib
import hmac

import pytest

from lib import trusted_proxy

pytestmark = pytest.mark.unit

SECRET = 'front-door-secret'
NOW = 1_800_000_000.0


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
