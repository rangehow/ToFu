"""The HTTP auth gate trusts a front-door peer only through a signed claim."""
from __future__ import annotations

from types import SimpleNamespace

import pytest

from lib import trusted_proxy
from routes.api_v1 import auth

pytestmark = pytest.mark.unit

SECRET = 'front-door-secret'


def context(monkeypatch, *, direct='127.0.0.1', headers=None):
    monkeypatch.setattr(auth, 'request', SimpleNamespace(
        remote_addr=direct, headers=headers or {}))
    monkeypatch.setattr(auth, 'current_app', SimpleNamespace(secret_key=SECRET))


def signed_headers(peer, *, timestamp=None):
    import time
    stamp = int(time.time() if timestamp is None else timestamp)
    return {
        trusted_proxy.PEER_HEADER: peer,
        trusted_proxy.TIMESTAMP_HEADER: str(stamp),
        trusted_proxy.PROOF_HEADER: trusted_proxy.sign(SECRET, peer, stamp),
    }


def test_direct_mode_keeps_the_socket_peer(monkeypatch):
    monkeypatch.delenv(trusted_proxy.TRUST_ENV, raising=False)
    context(monkeypatch)
    assert auth._remote_is_loopback() is True


def test_trusted_proxy_requires_a_valid_claim_even_on_loopback(monkeypatch):
    monkeypatch.setenv(trusted_proxy.TRUST_ENV, '1')
    context(monkeypatch)
    assert auth._remote_is_loopback() is False


def test_trusted_proxy_accepts_a_signed_remote_peer(monkeypatch):
    monkeypatch.setenv(trusted_proxy.TRUST_ENV, '1')
    context(monkeypatch, headers=signed_headers('203.0.113.9'))
    assert auth._remote_is_loopback() is False


def test_trusted_proxy_accepts_a_signed_loopback_peer(monkeypatch):
    monkeypatch.setenv(trusted_proxy.TRUST_ENV, '1')
    context(monkeypatch, headers=signed_headers('127.0.0.1'))
    assert auth._remote_is_loopback() is True


def test_trusted_proxy_rejects_forged_or_stale_claims(monkeypatch):
    monkeypatch.setenv(trusted_proxy.TRUST_ENV, '1')
    forged = signed_headers('127.0.0.1')
    forged[trusted_proxy.PROOF_HEADER] = '0' * 64
    context(monkeypatch, headers=forged)
    assert auth._remote_is_loopback() is False
    stale = signed_headers('127.0.0.1', timestamp=1)
    context(monkeypatch, headers=stale)
    assert auth._remote_is_loopback() is False
