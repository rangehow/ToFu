"""The HTTP auth gate trusts front-door peer and principal claims only when signed."""
from __future__ import annotations

import asyncio
import time
from types import SimpleNamespace

import pytest
from quart import Quart, g

from lib import trusted_proxy
from lib.api_keys._context import AuthContext
from routes.api_v1 import auth

pytestmark = pytest.mark.unit

SECRET = 'front-door-secret'


def context(monkeypatch, *, direct='127.0.0.1', headers=None):
    monkeypatch.setattr(auth, 'request', SimpleNamespace(
        remote_addr=direct, headers=headers or {}))
    monkeypatch.setattr(auth, 'current_app', SimpleNamespace(secret_key=SECRET))


def signed_headers(peer, *, timestamp=None):
    stamp = int(time.time() if timestamp is None else timestamp)
    return {
        trusted_proxy.PEER_HEADER: peer,
        trusted_proxy.TIMESTAMP_HEADER: str(stamp),
        trusted_proxy.PROOF_HEADER: trusted_proxy.sign(SECRET, peer, stamp),
    }


def _make_auth_app() -> Quart:
    app = Quart(__name__)
    app.secret_key = SECRET
    app.before_request(auth.auth_before_request)

    @app.get('/api/v4/usage')
    @auth.require_scope('usage')
    async def usage():
        ctx = auth.current_auth()
        principal = auth.request_principal()
        return {
            'key_id': ctx.key_id if ctx else None,
            'name': ctx.name if ctx else None,
            'owner_user_id': principal.owner_user_id,
            'subject_id': principal.subject_id,
            'account_user_id': ctx.account_user_id if ctx else None,
            'scopes': sorted(ctx.scopes) if ctx else [],
            'tenant_id': ctx.tenant_id if ctx else None,
        }

    @app.get('/api/health')
    async def health():
        ctx = auth.current_auth()
        return {'ok': True, 'key_id': ctx.key_id if ctx else None}

    @app.post('/api/desktop/poll')
    async def desktop_poll():
        ctx = auth.current_auth()
        return {
            'key_id': ctx.key_id if ctx else None,
            'owner_user_id': ctx.owner_user_id if ctx else None,
            'bridge': getattr(g, 'bridge_auth_context', None) is not None,
        }

    return app


def _sample_principal(*, scopes=('usage',), via_open_mode=False) -> AuthContext:
    return AuthContext(
        key_id='key-1',
        name='Owner Key',
        scopes=frozenset(scopes),
        rate_limit_rpm=0,
        rate_limit_tpd=0,
        via_open_mode=via_open_mode,
        owner_user_id=7,
        account_user_id='acct-7',
        tenant_id='tenant-a',
    )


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


def test_signed_principal_claim_skips_duplicate_storage_lookup_and_enforces_scopes(monkeypatch):
    monkeypatch.setenv(trusted_proxy.TRUST_ENV, '1')
    monkeypatch.setattr(auth, '_mode_requires_credential', lambda: True)
    monkeypatch.setattr(auth, 'is_multi_user', lambda: False)
    monkeypatch.setattr(auth, 'record_usage', lambda *a, **kw: None)

    storage_calls: list[str] = []

    def forbidden_validate(token: str):
        storage_calls.append(token)
        pytest.fail(f'storage credential.validate must not be called again (got {token!r})')

    monkeypatch.setattr(auth, 'validate_token', forbidden_validate)

    app = _make_auth_app()
    now = int(time.time())
    usage_ctx = _sample_principal(scopes=('chat', 'usage'))
    usage_headers = {
        'Authorization': 'Bearer tofu_live_already_validated_at_front_door',
        **trusted_proxy.signed_principal_headers(SECRET, usage_ctx, now),
    }
    chat_only_headers = {
        'Authorization': 'Bearer tofu_live_already_validated_at_front_door',
        **trusted_proxy.signed_principal_headers(SECRET, _sample_principal(scopes=('chat',)), now),
    }

    async def exercise():
        async with app.test_app():
            client = app.test_client()
            ok = await client.get('/api/v4/usage', headers=usage_headers)
            assert ok.status_code == 200
            body = await ok.get_json()
            assert body == {
                'key_id': 'key-1',
                'name': 'Owner Key',
                'owner_user_id': 7,
                'subject_id': 'key-1',
                'account_user_id': 'acct-7',
                'scopes': ['chat', 'usage'],
                'tenant_id': 'tenant-a',
            }

            forbidden = await client.get('/api/v4/usage', headers=chat_only_headers)
            assert forbidden.status_code == 403

    asyncio.run(exercise())
    assert storage_calls == []


def test_invalid_expired_or_tampered_principal_claim_fails_closed(monkeypatch):
    monkeypatch.setenv(trusted_proxy.TRUST_ENV, '1')
    monkeypatch.setattr(auth, '_mode_requires_credential', lambda: True)
    monkeypatch.setattr(auth, 'is_multi_user', lambda: False)
    monkeypatch.setattr(auth, 'record_usage', lambda *a, **kw: None)

    def forbidden_validate(_token: str):
        pytest.fail('invalid proxy principal claim must fail closed before storage lookup')

    monkeypatch.setattr(auth, 'validate_token', forbidden_validate)

    app = _make_auth_app()
    now = int(time.time())
    ctx = _sample_principal(scopes=('usage',))

    tampered = trusted_proxy.signed_principal_headers(SECRET, ctx, now)
    tampered[trusted_proxy.PRINCIPAL_PROOF_HEADER] = '0' * 64

    expired = trusted_proxy.signed_principal_headers(
        SECRET, ctx, now - trusted_proxy.MAX_SKEW_SECONDS - 10)

    partial = {trusted_proxy.PRINCIPAL_HEADER: trusted_proxy.encode_principal(ctx)}

    open_mode_claim = trusted_proxy.signed_principal_headers(
        SECRET, _sample_principal(scopes=('admin',), via_open_mode=True), now)

    async def exercise():
        async with app.test_app():
            client = app.test_client()
            for bad_headers in (tampered, expired, partial, open_mode_claim):
                # Even when accompanied by a Bearer token, fail closed 401.
                merged = {'Authorization': 'Bearer tofu_live_valid', **bad_headers}
                reply = await client.get('/api/v4/usage', headers=merged)
                assert reply.status_code == 401, bad_headers
            # Tampered claim also fails closed on public routes.
            public_reply = await client.get('/api/health', headers=tampered)
            assert public_reply.status_code == 401

    asyncio.run(exercise())


def test_absent_principal_claim_and_direct_mode_keep_normal_validation(monkeypatch):
    monkeypatch.setattr(auth, '_mode_requires_credential', lambda: True)
    monkeypatch.setattr(auth, 'is_multi_user', lambda: False)
    monkeypatch.setattr(auth, 'record_usage', lambda *a, **kw: None)

    validated: list[str] = []
    expected_ctx = _sample_principal(scopes=('usage',))

    def fake_validate(token: str):
        validated.append(token)
        return expected_ctx if token == 'tofu_live_ok' else None

    monkeypatch.setattr(auth, 'validate_token', fake_validate)
    app = _make_auth_app()
    now = int(time.time())
    valid_signed = trusted_proxy.signed_principal_headers(SECRET, expected_ctx, now)

    async def exercise():
        async with app.test_app():
            client = app.test_client()
            # 1. Behind trusted proxy, absent principal headers still validate via storage.
            monkeypatch.setenv(trusted_proxy.TRUST_ENV, '1')
            unauthed = await client.get('/api/v4/usage')
            assert unauthed.status_code == 401
            authed = await client.get(
                '/api/v4/usage', headers={'Authorization': 'Bearer tofu_live_ok'})
            assert authed.status_code == 200

            # 2. Direct mode (TOFU_BEHIND_TRUSTED_PROXY unset) ignores signed principal headers!
            monkeypatch.delenv(trusted_proxy.TRUST_ENV, raising=False)
            ignored = await client.get('/api/v4/usage', headers=valid_signed)
            assert ignored.status_code == 401

    asyncio.run(exercise())
    assert validated == ['tofu_live_ok']


def test_bridge_endpoint_adopts_signed_bridge_principal_and_rejects_non_bridge(monkeypatch):
    monkeypatch.setenv(trusted_proxy.TRUST_ENV, '1')
    monkeypatch.setattr(auth, 'is_multi_user', lambda: False)

    import lib.bridge_auth as bridge_auth

    def forbidden_bridge_resolve(*_args, **_kwargs):
        pytest.fail('bridge storage lookup must not run when signed principal claim is present')

    monkeypatch.setattr(bridge_auth, 'resolve_bridge_credential', forbidden_bridge_resolve)

    app = _make_auth_app()
    now = int(time.time())
    bridge_headers = trusted_proxy.signed_principal_headers(
        SECRET, _sample_principal(scopes=('agents:bridge',)), now)
    non_bridge_headers = trusted_proxy.signed_principal_headers(
        SECRET, _sample_principal(scopes=('usage',)), now)
    open_bridge_headers = trusted_proxy.signed_principal_headers(
        SECRET, _sample_principal(scopes=('agents:bridge',), via_open_mode=True), now)

    async def exercise():
        async with app.test_app():
            client = app.test_client()
            ok = await client.post('/api/desktop/poll', headers=bridge_headers)
            assert ok.status_code == 200
            assert await ok.get_json() == {
                'key_id': 'key-1',
                'owner_user_id': 7,
                'bridge': True,
            }
            denied_scope = await client.post('/api/desktop/poll', headers=non_bridge_headers)
            assert denied_scope.status_code == 401
            denied_open = await client.post('/api/desktop/poll', headers=open_bridge_headers)
            assert denied_open.status_code == 401

    asyncio.run(exercise())
