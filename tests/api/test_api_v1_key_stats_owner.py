"""Credential-health reads and overrides stay in the request owner's namespace.

Dispatch records one durable key-health namespace per owner
(``Slot.key_stats_provider_id`` -> ``owner:<owner>:<provider>``). The HTTP
surface must derive that namespace from the authenticated principal, never
from a process-wide default, and must refuse a caller-supplied namespace that
belongs to another owner.
"""

from __future__ import annotations

import asyncio

import pytest
from quart import Quart, g

pytestmark = pytest.mark.unit

OWNER_ONE = 'owner:1:provider-a'
OWNER_TWO = 'owner:2:provider-b'


def _run(coro):
    return asyncio.run(coro)


def _principal(owner: int):
    from lib.identity import PrincipalContext

    return PrincipalContext.user(
        subject_id=f'test-owner-{owner}', owner_user_id=owner)


def _snapshot():
    return {
        'day': '2026-11-26',
        'min_attempts': 5,
        'min_success_rate': 0.5,
        'keys': {
            f'{OWNER_ONE}::key-a': {
                'success': 1, 'failure': 0, 'total': 1,
                'last_error': 'owner one secret diagnostic',
            },
            f'{OWNER_TWO}::key-b': {
                'success': 2, 'failure': 0, 'total': 2,
            },
        },
    }


def test_key_stats_read_only_exposes_the_request_owners_namespace(monkeypatch):
    from lib import key_stats
    from routes import common

    monkeypatch.setattr(key_stats, 'get_all_stats', _snapshot)
    app = Quart(__name__)

    async def exercise():
        async with app.test_request_context('/api/v4/dispatch/key-stats'):
            g.principal_context = _principal(2)
            response, status = common.dispatch_key_stats()
            body = await response.get_json()
            assert status == 200
            assert body['key_namespace'] == 'owner:2:'
            assert set(body['providers']) == {OWNER_TWO}, (
                'a foreign owner credential row was visible')
            assert 'owner one secret diagnostic' not in (
                await response.get_data(as_text=True))

    _run(exercise())


def test_key_override_cannot_target_another_owners_provider(monkeypatch):
    from lib import key_stats
    from routes import common

    calls = []
    monkeypatch.setattr(
        key_stats, 'set_key_override',
        lambda provider, key, enabled: (
            calls.append(('set', provider, key, enabled)) or {'enabled': enabled}))
    monkeypatch.setattr(
        key_stats, 'clear_key_override',
        lambda provider, key: (
            calls.append(('clear', provider, key)) or {'enabled': True}))
    monkeypatch.setattr(
        common, 'parse_body',
        lambda **_kwargs: {
            'provider_id': OWNER_ONE,
            'key_name': 'key-a',
            'enabled': False,
        })
    app = Quart(__name__)

    async def exercise():
        async with app.test_request_context(
                '/api/v4/dispatch/key-override', method='POST'):
            g.principal_context = _principal(2)
            response, status = common.dispatch_key_override()
            body = await response.get_json()
            assert status == 403, body
            assert calls == [], 'a foreign owner credential override was written'

    _run(exercise())


def test_key_override_rejects_an_unnamespaced_provider(monkeypatch):
    from lib import key_stats
    from routes import common

    calls = []
    monkeypatch.setattr(
        key_stats, 'set_key_override',
        lambda provider, key, enabled: (
            calls.append(('set', provider, key, enabled)) or {'enabled': enabled}))
    monkeypatch.setattr(
        common, 'parse_body',
        lambda **_kwargs: {
            'provider_id': 'provider-a',
            'key_name': 'key-a',
            'enabled': False,
        })
    app = Quart(__name__)

    async def exercise():
        async with app.test_request_context(
                '/api/v4/dispatch/key-override', method='POST'):
            g.principal_context = _principal(2)
            _response, status = common.dispatch_key_override()
            assert status == 403
            assert calls == []

    _run(exercise())


def _slot(owner: int, *, model: str, base_url: str, diagnostic: str) -> dict:
    return {
        'owner_user_id': owner,
        'key': f'credential-{owner}',
        'model': model,
        'provider_id': f'owner:{owner}:provider',
        'capabilities': ['text'],
        'base_url': base_url,
        'requests_5h': 1,
        'total_requests': 1,
        'total_errors': 0,
        'consecutive_errors': 0,
        'rpm_current': 0,
        'rpm_limit': 0,
        'latency_ema_ms': 10.0,
        'ttft_ema_ms': 5.0,
        'throughput_ema_tps': 100.0,
        'inflight': 0,
        'available': True,
        'last_error_time': 0.0,
        'last_error_msg': diagnostic,
    }


def test_dispatch_telemetry_only_aggregates_the_request_owners_slots(monkeypatch):
    """Quota, endpoint metrics and model health are owner-scoped, not fleet-wide."""
    from routes import common

    slots = [
        _slot(1, model='owner-one-model', base_url='https://one.example',
              diagnostic='owner one private diagnostic'),
        _slot(2, model='owner-two-model', base_url='https://two.example',
              diagnostic='owner two diagnostic'),
    ]

    class _StubDispatcher:
        def get_slots_info(self):
            return slots

    monkeypatch.setattr('lib.llm_dispatch.get_dispatcher',
                        lambda: _StubDispatcher())
    app = Quart(__name__)

    async def exercise():
        import json

        async with app.test_request_context('/api/v4/dispatch/quota'):
            g.principal_context = _principal(2)
            for operation in (common.dispatch_quota,
                              common.dispatch_endpoint_metrics,
                              common.dispatch_model_health):
                response, status = operation()
                assert status == 200
                encoded = json.dumps(await response.get_json())
                assert 'owner-one-model' not in encoded, operation.__name__
                assert 'one.example' not in encoded, operation.__name__
                assert 'owner one private diagnostic' not in encoded, operation.__name__
                assert 'owner-two-model' in encoded, operation.__name__

    _run(exercise())


def test_key_stats_http_surface_uses_the_request_owner(flask_client, monkeypatch):
    """The mounted v4 route derives the namespace from the request principal."""
    from lib import key_stats
    from routes import common

    monkeypatch.setattr(key_stats, 'get_all_stats', _snapshot)
    monkeypatch.setattr(common, 'request_user_id', lambda: 2)
    response = flask_client.get('/api/v4/dispatch/key-stats')
    assert response.status_code == 200
    body = response.get_json()
    assert body['key_namespace'] == 'owner:2:'
    assert set(body['providers']) == {OWNER_TWO}


def test_key_override_accepts_the_request_owners_provider(monkeypatch):
    from lib import key_stats
    from routes import common

    calls = []
    monkeypatch.setattr(
        key_stats, 'set_key_override',
        lambda provider, key, enabled: (
            calls.append(('set', provider, key, enabled)) or {'enabled': enabled}))
    monkeypatch.setattr(
        common, 'parse_body',
        lambda **_kwargs: {
            'provider_id': OWNER_TWO,
            'key_name': 'key-b',
            'enabled': False,
        })
    app = Quart(__name__)

    async def exercise():
        async with app.test_request_context(
                '/api/v4/dispatch/key-override', method='POST'):
            g.principal_context = _principal(2)
            response, status = common.dispatch_key_override()
            assert status == 200, await response.get_json()
            assert calls == [('set', OWNER_TWO, 'key-b', False)]

    _run(exercise())
