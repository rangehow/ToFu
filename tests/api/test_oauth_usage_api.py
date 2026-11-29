"""Public v4 subscription usage projection: local record, owner-scoped."""
import asyncio
import copy
from types import SimpleNamespace

import pytest

pytestmark = pytest.mark.unit


def _app(monkeypatch):
    from quart import g, request
    from lib.api_keys import local_admin_context
    from lib.api_v4 import attach_v4_envelope, copy_blueprint_to_v4
    from lib.app.app_factory import create_base_app
    from lib.http_transport.error_handlers import register_http_error_handlers
    from lib.identity import PrincipalContext
    from routes.api_v1.oauth import api_v1_oauth_bp
    from routes.api_v1 import oauth_accounts

    app = create_base_app(__name__, {'TESTING': True})
    register_http_error_handlers(app)
    app.register_blueprint(attach_v4_envelope(copy_blueprint_to_v4(api_v1_oauth_bp, name='oauth_usage_test_v4')))

    @app.before_request
    async def identity_fixture():
        if request.headers.get('X-Fixture-Anonymous'):
            return
        g.auth_ctx = local_admin_context()
        g.principal_context = PrincipalContext.user(subject_id='usage-fixture', owner_user_id=31,
                                                    tenant_id='usage-api-fixture')

    return app, oauth_accounts


def test_usage_requires_admin_and_exact_parameters(monkeypatch):
    app, _ = _app(monkeypatch)

    async def exercise():
        client = app.test_client()
        assert (await client.get('/api/v4/oauth/usage', headers={'X-Fixture-Anonymous': '1'})).status_code == 401
        assert (await client.get('/api/v4/oauth/usage?provider=codex')).status_code == 400

    asyncio.run(exercise())


@pytest.mark.parametrize('failure', ['storage', 'routing'])
def test_usage_reports_unavailable_when_the_record_cannot_be_read(monkeypatch, failure):
    from lib.agent_core.storage_errors import StorageError
    from lib.model_routing.domain import ModelRoutingError
    from lib.oauth import account_usage

    app, oauth_accounts = _app(monkeypatch)
    monkeypatch.setattr('lib.pricing.get_pricing_data', lambda: {
        'usdRates': {'CNY': 7.0}, 'exchangeRateSource': 'api',
        'exchangeRateUpdated': 123})
    monkeypatch.setattr(oauth_accounts, '_service', lambda: SimpleNamespace(
        repository=SimpleNamespace(),
        directory=lambda boundary: {'subscriptions': []}))

    def refuse(*args, **kwargs):
        raise (StorageError('database_unavailable', 'Storage sidecar is unavailable', True)
               if failure == 'storage' else
               ModelRoutingError('model-routing authority is temporarily unavailable'))

    if failure == 'storage':
        monkeypatch.setattr(account_usage, 'load_subscription_usage', refuse)
    else:
        monkeypatch.setattr(oauth_accounts, '_plan_provider_ids', refuse)

    async def exercise():
        client = app.test_client()
        resp = await client.get('/api/v4/oauth/usage')
        assert resp.status_code == 200
        data = (await resp.get_json())['data']
        assert 'planQuotas' not in data
        assert data == {
            'source': 'local_record', 'status': 'unavailable',
            'subscriptionPricing': {
                'exchangeRate': {'usdToCny': 7.0, 'source': 'api',
                                 'updatedAt': 123},
                'providers': {}, 'revision': 0}}

    asyncio.run(exercise())


def test_usage_projects_logins_and_configured_plans(monkeypatch):
    from lib.oauth import account_usage
    from lib.provider import provider_template_recipes

    app, oauth_accounts = _app(monkeypatch)
    monkeypatch.setattr('lib.pricing.get_pricing_data', lambda: {
        'usdRates': {'CNY': 7.0}, 'exchangeRateSource': 'api',
        'exchangeRateUpdated': 123})
    directory = {'subscriptions': [
        {'provider': 'glm-coding-plan', 'name': 'GLM Coding Plan',
         'brand': 'generic', 'method': 'plan_key', 'multi_account': True,
         'connected': True, 'account_count': 2, 'ready_account_count': 2,
         'default_account_id': None, 'model_count': 0,
         'key_console_url': '', 'terms_url': ''},
        {'provider': 'bailian_coding_plan', 'name': 'Bailian Coding Plan',
         'brand': 'qwen', 'method': 'plan_key', 'multi_account': True,
         'connected': True, 'account_count': 1, 'ready_account_count': 1,
         'default_account_id': None, 'model_count': 0,
         'key_console_url': '', 'terms_url': ''},
    ]}
    monkeypatch.setattr(oauth_accounts, '_service', lambda: SimpleNamespace(
        repository=SimpleNamespace(),
        directory=lambda boundary: directory))
    monkeypatch.setattr(oauth_accounts, 'ModelRoutingRepository', lambda: SimpleNamespace(
        get=lambda boundary: SimpleNamespace(document={'providers': [
            {'provider_id': 'glm-coding-plan'}, {'provider_id': 'ordinary-api-key'}]})))
    monkeypatch.setattr(provider_template_recipes, 'load_provider_templates', lambda: [
        {'key': 'glm-coding-plan', 'category': 'subscription'},
        {'key': 'ordinary-api-key', 'category': 'relay'},
        {'key': 'absent-plan', 'category': 'subscription'},
    ])
    captured = {}
    summary = {'source': 'local_record',
               'providers': {'claude': {'requests': 2, 'tokens': 30, 'costUsd': 0.5,
                                        'pricedRequests': 2, 'firstUsedAtMs': 1, 'lastUsedAtMs': 2,
                                        'days': {'1970-01-01': {'requests': 2, 'tokens': 30, 'costUsd': 0.5}}}},
               'plans': {'glm-coding-plan': {'requests': 1, 'tokens': 15, 'costUsd': 0.1,
                                             'pricedRequests': 1, 'firstUsedAtMs': 1, 'lastUsedAtMs': 1,
                                             'days': {}}},
               'window': {'fromMs': 1, 'toMs': 2}, 'conversationsScanned': 1,
               'truncated': False}

    def fake_load(owner_user_id, *, plan_provider_ids=(), **kwargs):
        captured['owner'] = owner_user_id
        captured['plans'] = list(plan_provider_ids)
        return copy.deepcopy(summary)

    monkeypatch.setattr(account_usage, 'load_subscription_usage', fake_load)

    async def exercise():
        client = app.test_client()
        resp = await client.get('/api/v4/oauth/usage')
        assert resp.status_code == 200
        data = (await resp.get_json())['data']
        pricing = data.pop('subscriptionPricing')
        assert data == summary
        assert 'planQuotas' not in data
        assert pricing['exchangeRate'] == {
            'usdToCny': 7.0, 'source': 'api', 'updatedAt': 123}
        assert pricing['providers']['glm-coding-plan'] == {
            'status': 'unknown', 'tiers': [],
            'missing': 'not_published', 'accountCount': 2}
        bailian = pricing['providers']['bailian_coding_plan']
        assert bailian['status'] == 'known'
        assert bailian['selectionSource'] == 'published'
        assert bailian['selected']['name'] == 'Pro'
        assert bailian['selected']['amount'] == 200.0
        assert bailian['selected']['amountUsd'] == 28.571429
        assert bailian['accountCount'] == 1
        assert bailian['monthlyPriceUsd'] == 28.571429

    asyncio.run(exercise())
    assert captured == {'owner': 31, 'plans': ['glm-coding-plan']}


def test_usage_ranks_an_owner_selected_tier_and_keeps_the_revision(monkeypatch):
    from lib.oauth import account_usage

    app, oauth_accounts = _app(monkeypatch)
    monkeypatch.setattr('lib.pricing.get_pricing_data', lambda: {
        'usdRates': {'CNY': 7.0}, 'exchangeRateSource': 'api',
        'exchangeRateUpdated': 123})
    directory = {'revision': 9, 'tierSelections': {'opencode_go': 'Go Plus'},
                 'subscriptions': [
                     {'provider': 'opencode_go', 'account_count': 2,
                      'connected': True, 'selectedTier': 'Go Plus'}]}
    monkeypatch.setattr(oauth_accounts, '_service', lambda: SimpleNamespace(
        repository=SimpleNamespace(), directory=lambda boundary: directory))
    monkeypatch.setattr(account_usage, 'load_subscription_usage',
                        lambda *args, **kwargs: {'source': 'local_record'})
    monkeypatch.setattr(oauth_accounts, '_plan_provider_ids', lambda boundary: [])

    async def exercise():
        client = app.test_client()
        resp = await client.get('/api/v4/oauth/usage')
        assert resp.status_code == 200
        pricing = (await resp.get_json())['data']['subscriptionPricing']
        assert pricing['revision'] == 9
        row = pricing['providers']['opencode_go']
        assert row['status'] == 'known'
        assert row['selectionSource'] == 'owner'
        assert row['selected']['name'] == 'Go Plus'
        assert row['accountCount'] == 2
        assert row['monthlyPriceUsd'] == 80.0

    asyncio.run(exercise())


def test_usage_keeps_an_explicitly_cleared_tier_unranked(monkeypatch):
    from lib.oauth import account_usage

    app, oauth_accounts = _app(monkeypatch)
    monkeypatch.setattr('lib.pricing.get_pricing_data', lambda: {
        'usdRates': {'CNY': 7.0}, 'exchangeRateSource': 'api',
        'exchangeRateUpdated': 123})
    directory = {'revision': 4, 'tierSelections': {'opencode_go': None},
                 'subscriptions': [
                     {'provider': 'opencode_go', 'account_count': 1,
                      'connected': True, 'selectedTier': None}]}
    monkeypatch.setattr(oauth_accounts, '_service', lambda: SimpleNamespace(
        repository=SimpleNamespace(), directory=lambda boundary: directory))
    monkeypatch.setattr(account_usage, 'load_subscription_usage',
                        lambda *args, **kwargs: {'source': 'local_record'})
    monkeypatch.setattr(oauth_accounts, '_plan_provider_ids', lambda boundary: [])

    async def exercise():
        client = app.test_client()
        resp = await client.get('/api/v4/oauth/usage')
        assert resp.status_code == 200
        row = (await resp.get_json())['data']['subscriptionPricing']['providers']['opencode_go']
        assert row['status'] == 'unknown'
        assert row['missing'] == 'tier_cleared'
        assert 'monthlyPriceUsd' not in row

    asyncio.run(exercise())


def test_tier_commands_record_the_owner_choice_and_its_clear(monkeypatch):
    app, oauth_accounts = _app(monkeypatch)
    calls = []

    class Service:
        repository = SimpleNamespace()

        def select_tier(self, boundary, provider, tier, revision):
            calls.append(('select', boundary.owner_user_id, provider, tier, revision))
            return revision + 1

        def clear_tier(self, boundary, provider, revision):
            calls.append(('clear', boundary.owner_user_id, provider, revision))
            return revision + 1

        def directory(self, boundary):
            return {'revision': 0, 'subscriptions': []}

    monkeypatch.setattr(oauth_accounts, '_service', lambda: Service())

    async def exercise():
        client = app.test_client()
        resp = await client.post('/api/v4/oauth/accounts/commands', json={
            'action': 'select_tier', 'provider': 'codex', 'tier': 'Pro 200',
            'expected_revision': 3})
        assert resp.status_code == 200
        assert (await resp.get_json())['data'] == {'revision': 4}
        resp = await client.post('/api/v4/oauth/accounts/commands', json={
            'action': 'clear_tier', 'provider': 'codex', 'expected_revision': 4})
        assert resp.status_code == 200
        assert (await resp.get_json())['data'] == {'revision': 5}

    asyncio.run(exercise())
    assert calls == [
        ('select', 31, 'codex', 'Pro 200', 3),
        ('clear', 31, 'codex', 4),
    ]


def test_an_unknown_tier_is_a_bad_request(monkeypatch):
    from lib.model_routing.domain import ModelRoutingError

    app, oauth_accounts = _app(monkeypatch)

    class Service:
        repository = SimpleNamespace()

        def select_tier(self, boundary, provider, tier, revision):
            raise ModelRoutingError('Unknown subscription tier',
                                    kind='subscription_tier_invalid')

    monkeypatch.setattr(oauth_accounts, '_service', lambda: Service())

    async def exercise():
        client = app.test_client()
        resp = await client.post('/api/v4/oauth/accounts/commands', json={
            'action': 'select_tier', 'provider': 'codex', 'tier': 'Nope',
            'expected_revision': 3})
        assert resp.status_code == 400

    asyncio.run(exercise())


def test_usage_never_reads_provider_meters(monkeypatch):
    """The local projection must not wait for a vendor network call."""
    from lib.oauth import account_usage
    from lib.provider import plan_quota

    app, oauth_accounts = _app(monkeypatch)
    monkeypatch.setattr(account_usage, 'load_subscription_usage',
                        lambda *args, **kwargs: {'source': 'local_record'})

    def unexpected(*args, **kwargs):
        raise AssertionError('the usage projection read provider meters')

    monkeypatch.setattr(plan_quota, 'load_plan_quotas', unexpected)

    async def exercise():
        client = app.test_client()
        resp = await client.get('/api/v4/oauth/usage')
        assert resp.status_code == 200
        assert 'planQuotas' not in (await resp.get_json())['data']

    asyncio.run(exercise())


def test_usage_quotas_requires_admin_and_exact_parameters(monkeypatch):
    app, _ = _app(monkeypatch)

    async def exercise():
        client = app.test_client()
        assert (await client.get('/api/v4/oauth/usage/quotas',
                                 headers={'X-Fixture-Anonymous': '1'})).status_code == 401
        assert (await client.get('/api/v4/oauth/usage/quotas?provider=codex')).status_code == 400

    asyncio.run(exercise())


def test_usage_quotas_includes_a_connected_plans_provider_meters(monkeypatch):
    from lib.oauth import account_usage
    from lib.provider import plan_quota

    app, oauth_accounts = _app(monkeypatch)
    monkeypatch.setattr(oauth_accounts, '_plan_provider_ids',
                        lambda boundary: ['opencode_go'])
    monkeypatch.setattr(oauth_accounts, '_service',
                        lambda: SimpleNamespace(
                            repository='owner-repository',
                            directory=lambda boundary: {'subscriptions': []}))
    monkeypatch.setattr(
        account_usage, 'load_subscription_usage',
        lambda *args, **kwargs: {'source': 'local_record'})
    monkeypatch.setattr(plan_quota, 'PLAN_READERS', {
        'opencode_go': lambda repository, boundary: {
            'source': 'provider_api', 'status': 'ok', 'captured_at': 10,
            'windows': [{'name': 'rolling', 'used_percent': 0.0,
                         'remaining_percent': 100.0}]}})

    async def exercise():
        client = app.test_client()
        resp = await client.get('/api/v4/oauth/usage/quotas')
        assert resp.status_code == 200
        data = (await resp.get_json())['data']
        assert data['status'] == 'ok'
        assert data['readAt'] > 0
        assert data['planQuotas']['opencode_go']['status'] == 'ok'
        assert data['planQuotas']['opencode_go']['windows'] == [
            {'name': 'rolling', 'used_percent': 0.0,
             'remaining_percent': 100.0}]

    asyncio.run(exercise())


def test_plan_provider_failure_is_explicit_and_keeps_the_local_record(monkeypatch):
    from lib.oauth import account_usage
    from lib.provider import plan_quota

    app, oauth_accounts = _app(monkeypatch)
    monkeypatch.setattr(oauth_accounts, '_plan_provider_ids',
                        lambda boundary: ['opencode_go'])
    monkeypatch.setattr(oauth_accounts, '_service',
                        lambda: SimpleNamespace(
                            repository='owner-repository',
                            directory=lambda boundary: {'subscriptions': []}))
    local = {'source': 'local_record',
             'plans': {'opencode_go': {'requests': 3, 'tokens': 9,
                                       'costUsd': 0.2, 'pricedRequests': 3,
                                       'firstUsedAtMs': 1, 'lastUsedAtMs': 3,
                                       'days': {}}}}
    monkeypatch.setattr(account_usage, 'load_subscription_usage',
                        lambda *args, **kwargs: local)

    def refuse(repository, boundary):
        raise RuntimeError('provider reader crashed')

    monkeypatch.setattr(plan_quota, 'PLAN_READERS',
                        {'opencode_go': refuse})

    async def exercise():
        client = app.test_client()
        usage = await client.get('/api/v4/oauth/usage')
        assert usage.status_code == 200
        assert (await usage.get_json())['data']['plans'] == local['plans']
        resp = await client.get('/api/v4/oauth/usage/quotas')
        assert resp.status_code == 200
        data = (await resp.get_json())['data']
        assert data['status'] == 'unavailable'
        assert data['reason'] == 'read_failed'
        assert data['planQuotas'] == {}

    asyncio.run(exercise())


def test_a_connected_plan_without_a_usage_api_states_its_reason(monkeypatch):
    """The Bailian card names the credential it needs; it never shows an empty 0."""
    from lib.oauth import account_usage
    from lib.oauth.plan_accounts import account_id_for_credential
    from lib.provider import plan_quota

    account_id = account_id_for_credential('bailian_token_plan', 'cred_bailian')
    document = {
        'provider_accesses': [{'provider_access_id': 'pa_plan',
                               'provider_id': 'bailian_token_plan'}],
        'credentials': [{'credential_id': 'cred_bailian',
                         'provider_access_id': 'pa_plan', 'enabled': True,
                         'kind': 'api_key', 'secret_reference': 'plan-key'}],
        'subscription_accounts': [{'provider': 'bailian_token_plan',
                                   'account_id': account_id,
                                   'credential_id': 'cred_bailian',
                                   'is_default': True, 'method': 'api_key',
                                   'secret_reference': '', 'expires_at': 0}],
    }
    app, oauth_accounts = _app(monkeypatch)
    monkeypatch.setattr(oauth_accounts, '_plan_provider_ids',
                        lambda boundary: ['bailian_token_plan'])
    monkeypatch.setattr(oauth_accounts, '_service',
                        lambda: SimpleNamespace(
                            repository=SimpleNamespace(
                                get=lambda boundary: SimpleNamespace(
                                    document=document)),
                            directory=lambda boundary: {'subscriptions': []}))
    monkeypatch.setattr(
        account_usage, 'load_subscription_usage',
        lambda *args, **kwargs: {'source': 'local_record'})
    monkeypatch.setattr(plan_quota, 'PLAN_READERS', {})

    async def exercise():
        client = app.test_client()
        resp = await client.get('/api/v4/oauth/usage/quotas')
        assert resp.status_code == 200
        data = (await resp.get_json())['data']
        entry = data['planQuotas']['bailian_token_plan']
        assert entry['status'] == 'unavailable'
        assert entry['reason'] == 'account_credential_required'
        assert entry['accounts'][account_id]['reason'] == 'account_credential_required'
        assert entry['accounts'][account_id]['status'] == 'unavailable'
        # The local record is never replaced by, or blended into, this reason.
        usage = await client.get('/api/v4/oauth/usage')
        assert (await usage.get_json())['data']['source'] == 'local_record'

    asyncio.run(exercise())


def test_generated_client_matches_the_contract():
    import subprocess
    import sys
    from pathlib import Path

    root = Path(__file__).resolve().parents[2]
    result = subprocess.run([sys.executable, str(root / 'scripts/gen_oauth_usage.py'), '--check'],
                            capture_output=True, text=True)
    assert result.returncode == 0, result.stdout + result.stderr
