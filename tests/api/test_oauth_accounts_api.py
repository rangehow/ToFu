"""Public v4 account commands with synthetic upstream grants only."""
import asyncio
import subprocess
import sys
from pathlib import Path
from types import SimpleNamespace
from urllib.parse import parse_qs, urlsplit

import pytest

from tests.oauth.test_codex_account_flow import bearer

pytestmark = pytest.mark.unit


def test_subscription_account_contract_is_generated():
    root = Path(__file__).resolve().parents[2]
    result = subprocess.run(
        [sys.executable, str(root / 'scripts/gen_oauth_accounts.py'), '--check'],
        cwd=root, capture_output=True, text=True)
    assert result.returncode == 0, result.stderr + result.stdout


def test_codex_account_management_wire(monkeypatch):
    from quart import g, request
    from lib.api_keys import local_admin_context
    from lib.api_v4 import attach_v4_envelope, copy_blueprint_to_v4
    from lib.app.app_factory import create_base_app
    from lib.http_transport.error_handlers import register_http_error_handlers
    from lib.identity import PrincipalContext
    from lib.model_routing.repository import InMemoryModelRoutingRepository
    from lib.oauth import codex
    from routes.api_v1.oauth import api_v1_oauth_bp
    from routes.api_v1 import oauth_accounts

    repo = InMemoryModelRoutingRepository()
    monkeypatch.setattr(oauth_accounts, 'ModelRoutingRepository', lambda: repo)
    monkeypatch.setattr(codex, '_save_login_token', lambda *_: pytest.fail('singleton write'))
    monkeypatch.setattr(codex, '_oauth_http_post', lambda _url, payload, **_: SimpleNamespace(
        status_code=200, json=lambda: {'access_token': bearer(payload['code']),
                                      'id_token': bearer(payload['code']), 'refresh_token': 'never-return-this'}))
    app = create_base_app(__name__, {'TESTING': True})
    register_http_error_handlers(app)
    app.register_blueprint(attach_v4_envelope(copy_blueprint_to_v4(api_v1_oauth_bp, name='oauth_test_v4')))

    @app.before_request
    async def identity_fixture():
        if request.headers.get('X-Fixture-Anonymous'):
            return
        tenant = request.headers.get('X-Fixture-Tenant', 'account-api-fixture')
        g.auth_ctx = local_admin_context()
        g.principal_context = PrincipalContext.user(subject_id='oauth-fixture', owner_user_id=31, tenant_id=tenant)

    async def exercise():
        client = app.test_client()
        base = '/api/v4/oauth/accounts'

        async def command(action, expected=200, headers=None, **fields):
            resp = await client.post(base + '/commands', headers=headers or {},
                                     json={'provider': 'codex', 'action': action, **fields})
            assert resp.status_code == expected, await resp.get_data(as_text=True)
            text = await resp.get_data(as_text=True)
            assert all(value not in text for value in ('never-return-this', 'secret_reference', 'code_verifier', 'subject_fingerprint'))
            return (await resp.get_json()).get('data')

        async def flow(action, revision, **fields):
            result = await command(action, expected_revision=revision, method='browser', **fields)
            state = parse_qs(urlsplit(result['auth_url']).query)['state'][0]
            return result, state

        assert (await client.get(base + '?provider=codex', headers={'X-Fixture-Anonymous': '1'})).status_code == 401
        reject = await client.post(base + '/commands', json={
            'provider': 'codex', 'action': 'add', 'expected_revision': 0,
            'method': 'api_key', 'api_key': 'sk-not-an-api-key'})
        assert reject.status_code == 400
        reject_body = await reject.get_json()
        assert 'account sign-in' in reject_body['detail']
        assert 'not an API key' in reject_body['detail']
        for invalid in ('0', True, 0.0):
            await command('add', 400, expected_revision=invalid, method='browser')
        one, state = await flow('add', 0)
        assert (await client.get(base + '/flows/' + one['flow_id'], headers={'X-Fixture-Tenant': 'other'})).status_code == 404
        await command('complete', 404, headers={'X-Fixture-Tenant': 'other'}, flow_id=one['flow_id'], code='A', state=state)
        a = (await command('complete', flow_id=one['flow_id'], code='A', state=state))['account_id']
        second, state = await flow('add', 1)
        b = (await command('complete', flow_id=second['flow_id'], code='B', state=state))['account_id']
        assert a != b
        await command('default', account_id=b, expected_revision=2)
        await command('rename', 409, account_id=a, alias='work', expected_revision=2)
        await command('rename', account_id=a, alias='work', expected_revision=3)
        stale, stale_state = await flow('reauth', 4, account_id=a)
        active, state = await flow('reauth', 4, account_id=a)
        await command('complete', 404, flow_id=stale['flow_id'], code='A', state=stale_state)
        await command('complete', 404, flow_id=active['flow_id'], code='B', state=state)
        active, state = await flow('reauth', 4, account_id=a)
        assert (await command('complete', flow_id=active['flow_id'], code='A', state=state))['account_id'] == a
        await command('remove', account_id=b, expected_revision=5)
        result = (await (await client.get(base + '?provider=codex')).get_json())['data']
        assert result['provider'] == 'codex'
        assert result['revision'] == 6 and result['default_account_id'] is None
        assert result['usage'] == {
            'source': 'local_record', 'provider': 'codex', 'status': 'unavailable'}
        assert result['accounts'] == [{
            'account_id': a, 'alias': 'work', 'status': 'authorized',
            'method': 'oauth', 'credential_id': '', 'is_default': False,
            'key_hint': '', 'expires_at': result['accounts'][0]['expires_at'],
        }]
        assert result['accounts'][0]['expires_at'] > 0

    asyncio.run(exercise())


def _authored_plan_listing(provider, *_args, **_kwargs):
    """A key proof whose listing is the plan's own authored wire roster."""
    from lib.provider.provider_template_recipes import load_provider_templates

    template = next(row for row in load_provider_templates()
                    if row['key'] == provider)
    wires = sorted({str(wire) for recipe in template['offering_recipes']
                    for wire in (recipe.get('request_ids') or [recipe['model_id']])})
    return {'ok': True, 'model_count': len(wires), 'source': 'probe', 'url': '',
            'models': [{'model_id': wire, 'capabilities': ['text']}
                       for wire in wires]}


def test_account_commit_preserves_other_subscriptions(monkeypatch):
    from lib.model_routing.repository import InMemoryModelRoutingRepository, OwnerBoundary
    from lib.oauth import plan_accounts
    from lib.oauth.accounts import SubscriptionAccounts

    monkeypatch.setattr(plan_accounts, 'verify_plan_key', _authored_plan_listing)
    monkeypatch.setattr(plan_accounts, 'record_plan_catalog', lambda *a, **k: True)
    repo = InMemoryModelRoutingRepository()
    boundary = OwnerBoundary.create(52, 'accounts-fixture')
    service = SubscriptionAccounts(repo)
    one = service.add_plan(boundary, 'opencode_go', 0, api_key='sk-one')
    service.add_plan(boundary, 'minimax_mplan', 1, api_key='sk-two')
    service.update(boundary, 'opencode_go', one['account_id'], 2, action='remove')
    assert service.inventory(boundary, 'opencode_go')['accounts'] == []
    assert len(service.inventory(boundary, 'minimax_mplan')['accounts']) == 1


def test_plan_subscription_holds_many_key_accounts(monkeypatch):
    from quart import g
    from lib.api_keys import local_admin_context
    from lib.api_v4 import attach_v4_envelope, copy_blueprint_to_v4
    from lib.app.app_factory import create_base_app
    from lib.http_transport.error_handlers import register_http_error_handlers
    from lib.identity import PrincipalContext
    from lib.model_routing.repository import InMemoryModelRoutingRepository
    from lib.oauth import plan_accounts
    from routes.api_v1.oauth import api_v1_oauth_bp
    from routes.api_v1 import oauth_accounts

    repo = InMemoryModelRoutingRepository()
    monkeypatch.setattr(oauth_accounts, 'ModelRoutingRepository', lambda: repo)
    monkeypatch.setattr(plan_accounts, 'verify_plan_key', _authored_plan_listing)
    monkeypatch.setattr(plan_accounts, 'record_plan_catalog', lambda *a, **k: True)
    app = create_base_app(__name__, {'TESTING': True})
    register_http_error_handlers(app)
    app.register_blueprint(attach_v4_envelope(copy_blueprint_to_v4(api_v1_oauth_bp, name='oauth_plan_test_v4')))

    @app.before_request
    async def identity_fixture():
        g.auth_ctx = local_admin_context()
        g.principal_context = PrincipalContext.user(
            subject_id='plan-fixture', owner_user_id=41, tenant_id='plan-fixture')

    async def exercise():
        client = app.test_client()
        base = '/api/v4/oauth/accounts'

        async def command(action, expected=200, **fields):
            resp = await client.post(base + '/commands',
                                     json={'provider': 'opencode_go', 'action': action, **fields})
            assert resp.status_code == expected, await resp.get_data(as_text=True)
            text = await resp.get_data(as_text=True)
            assert all(value not in text for value in ('sk-plan-a', 'sk-plan-b', 'secret_reference'))
            return (await resp.get_json()).get('data')

        first = await command('add', method='api_key', api_key='sk-plan-a',
                              alias='Work', expected_revision=0)
        second = await command('add', method='api_key', api_key='sk-plan-b',
                               expected_revision=1)
        assert first['account_id'] != second['account_id']
        await command('add', 409, method='api_key', api_key='sk-plan-a',
                      expected_revision=2)
        inventory = (await (await client.get(base + '?provider=opencode_go')).get_json())['data']
        assert inventory['default_account_id'] == first['account_id']
        assert [row['alias'] for row in inventory['accounts']] == ['Work', '']
        assert {row['method'] for row in inventory['accounts']} == {'api_key'}
        await command('rename', account_id=second['account_id'], alias='Personal',
                      expected_revision=inventory['revision'])
        await command('default', account_id=second['account_id'], expected_revision=inventory['revision'] + 1)
        await command('reauth', account_id=second['account_id'], method='api_key',
                      api_key='sk-plan-c', expected_revision=inventory['revision'] + 2)
        await command('remove', account_id=first['account_id'], expected_revision=inventory['revision'] + 3)
        await command('remove', account_id=second['account_id'], expected_revision=inventory['revision'] + 4)
        final = (await (await client.get(base + '?provider=opencode_go')).get_json())['data']
        assert final['accounts'] == []
        directory = (await (await client.get('/api/v4/oauth/subscriptions')).get_json())['data']
        plan = next(row for row in directory['subscriptions'] if row['provider'] == 'opencode_go')
        assert plan['connected'] is False and plan['account_count'] == 0

    asyncio.run(exercise())
