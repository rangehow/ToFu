"""Subscription connect/open settings settle Codex supply before the UI reads it.

The old path provisioned a static plan table, then woke a background catalog
worker; a newly discovered wire was visible later but had no credential grant.
These tests pin the owner-initiated timing and the default-on, account-scoped
grant for *new admitted* models. Explicit owner disables survive.
"""
from __future__ import annotations

import asyncio
import base64
import copy
import hashlib
import json
from contextlib import nullcontext
from types import SimpleNamespace
from unittest import mock

import pytest

from lib.oauth import codex, codex_catalog, outbound
from lib.oauth.manager import _exchange
from lib.model_routing import (
    InMemoryModelRoutingRepository,
    ModelRef,
    NativeModelSelection,
    OwnerBoundary,
    compile_candidates,
    normalize_document,
)
from tests.model_routing.test_model_routing_contract import _full_document

pytestmark = pytest.mark.unit

ACCOUNT = 'subscription-discovery-account'
FINGERPRINT = hashlib.sha256(ACCOUNT.encode()).hexdigest()
BASE = 'gpt-5.5'
NEW_MODELS = ('gpt-6.1-sol', 'gpt-6.1-terra', 'gpt-6.2-astra')
UNKNOWN = 'gpt-9-subscription-pending'


def _bearer(account):
    auth = {'https://api.openai.com/auth': {'chatgpt_account_id': account}}
    claims = base64.urlsafe_b64encode(json.dumps(auth).encode()).rstrip(b'=').decode()
    return f'header.{claims}.signature'


def _catalog_payload(wires):
    # The provider's own /models response supplies the Offering's capability
    # and reasoning facts; exact Creator/Model facts remain in the maintained
    # first-party directory and pass the shared admission boundary.
    return {'models': [{
        'slug': wire,
        'display_name': wire,
        'visibility': 'list',
        'priority': index,
        'supported_in_api': True,
        'input_modalities': ['text', 'image'],
    } for index, wire in enumerate(wires)]}


def _response(wires):
    payload = _catalog_payload(wires)
    return SimpleNamespace(
        status_code=200,
        headers={'etag': 'catalog-etag'},
        content=json.dumps(payload).encode(),
        json=lambda: payload,
    )


@pytest.fixture
def subscription(tmp_path, monkeypatch):
    boundary = OwnerBoundary.create(1)
    repo = InMemoryModelRoutingRepository()
    before = normalize_document(_full_document())
    repo.compare_and_swap(boundary, before, expected_revision=0)
    token = {'access_token': _bearer(ACCOUNT), 'account_id': ACCOUNT}
    state = {
        'wires': [BASE, *NEW_MODELS, UNKNOWN],
        'headers': [],
        'route': 'direct',
        'refreshes': 0,
    }
    monkeypatch.setattr('runtime_guards.load_deployment_configuration',
                        lambda: SimpleNamespace(mode='personal'))
    monkeypatch.setattr(codex_catalog, '_cache_path',
                        lambda: str(tmp_path / 'catalog.json'))
    monkeypatch.setattr(codex_catalog, 'codex_client_version', lambda: '1.0.0')
    monkeypatch.setattr(codex_catalog, '_pending_catalog', None)
    monkeypatch.setattr(codex_catalog, '_registration_authority', repo.get)
    monkeypatch.setattr('lib.oauth.token_store.load_token', lambda _name: token)
    monkeypatch.setattr(codex, 'codex_get_valid_token_snapshot',
                        lambda **kw: codex._access_snapshot(token))
    monkeypatch.setattr('lib.desktop.egress.route_request',
                        lambda *a, **kw: state['route'])
    monkeypatch.setattr('lib.desktop.egress.egress_http',
                        lambda *a, **kw: _response(state['wires']))
    monkeypatch.setattr('lib.llm_dispatch.reset_dispatcher', lambda: None)

    def http_get(url, **kwargs):
        assert url == 'https://chatgpt.com/backend-api/codex/models?client_version=1.0.0'
        assert kwargs['allow_redirects'] is False
        assert kwargs['headers']['Authorization'] == f"Bearer {token['access_token']}"
        state['headers'].append(kwargs['headers'])
        state['refreshes'] += 1
        return _response(state['wires'])

    def provision(*, boundary):
        return outbound.provision_oauth_provider(
            'codex', owner_user_id=boundary.owner_user_id,
            tenant_id=boundary.tenant_id, repository=repo)

    monkeypatch.setattr('lib.http_transport.client.http_get', http_get)
    monkeypatch.setattr(codex_catalog, '_provision_from_best_available', provision)
    monkeypatch.setattr(codex_catalog, 'start_codex_catalog_refresher',
                        lambda **_kw: True)
    # Cold start: the static plan table is the only admitted supply.
    outbound.provision_oauth_provider('codex', owner_user_id=1, repository=repo)

    def refresh():
        result = codex_catalog.refresh_codex_subscription_catalog(
            owner_user_id=boundary.owner_user_id)
        assert result['ok'], result
        return repo.get(boundary)

    return SimpleNamespace(repo=repo, boundary=boundary, state=state,
                           before=before, refresh=refresh, token=token)


def _codex_access(document):
    return {row['provider_access_id'] for row in document['provider_accesses']
            if row['provider_id'] == 'oauth_codex'}


def _codex_credential(document):
    accesses = _codex_access(document)
    return next(row for row in document['credentials']
                if row['provider_access_id'] in accesses and row['kind'] == 'oauth')


def _offering(document, model_id):
    return next(row for row in document['offerings']
                if (row.get('model') or {}).get('model_id') == model_id
                or row.get('pending_model_id') == model_id)


def test_owner_refresh_settles_new_supply_without_waiting_for_the_worker(subscription):
    # A wake alone would leave the static table until a later poll. Failing on
    # that seam proves the owner-initiated refresh itself performs discovery.
    class _ForbiddenWake:
        def set(self):
            pytest.fail('owner refresh must not wait for the periodic worker')

    from lib.oauth import codex_catalog as catalog
    original = catalog._refresh_wake
    catalog._refresh_wake = _ForbiddenWake()
    try:
        authority = subscription.refresh()
    finally:
        catalog._refresh_wake = original

    document = authority.document
    status = outbound.managed_oauth_provider_status(
        'codex', owner_user_id=1, repository=subscription.repo)
    assert set(NEW_MODELS) <= set(status['model_ids'])
    assert subscription.state['refreshes'] == 1
    assert all(model_id in {row['model_id'] for row in document['models']
                            if row['creator_id'] == 'openai'}
               for model_id in NEW_MODELS)
    assert any(row.get('pending_model_id') == UNKNOWN
               for row in document['offerings'])
    assert UNKNOWN not in {row['model_id'] for row in document['models']}


def test_new_admitted_models_are_ready_enabled_granted_and_others_unchanged(subscription):
    authority = subscription.refresh()
    document = authority.document
    credential = _codex_credential(document)
    scoped = credential['authorization'].get('codex_account_grants', {}).get(FINGERPRINT, [])

    for model_id in NEW_MODELS:
        model = next(row for row in document['models']
                     if row['creator_id'] == 'openai' and row['model_id'] == model_id)
        offering = _offering(document, model_id)
        assert model['registration_state'] == 'ready'
        assert offering['enabled'] is True
        assert offering['identity_state'] == 'confirmed'
        assert {'text', 'vision'} <= set(offering['capabilities'])
        assert {'creator_id': 'openai', 'model_id': model_id,
                'wire_model_id': model_id} in scoped
        assert compile_candidates(
            document,
            NativeModelSelection(ModelRef('openai', model_id), None, 'oauth_codex'))

    # A pending unresolved supplier name does not mint an executable grant.
    pending = _offering(document, UNKNOWN)
    assert pending['identity_state'] == 'pending_identity'
    assert not any(row['model_id'] == UNKNOWN for row in scoped)
    assert outbound.managed_oauth_provider_status(
        'codex', owner_user_id=1, repository=subscription.repo)['provider_ready']

    before, after = subscription.before, document
    for collection in ('providers', 'provider_accesses', 'connections', 'credentials',
                       'offerings', 'deployments'):
        prior = [row for row in before[collection]
                 if row.get('provider_access_id') not in {'access-a', 'access-b'}
                 or collection in ('providers', 'provider_accesses')]
        current = [row for row in after[collection]
                   if row.get('provider_access_id') not in {'access-a', 'access-b'}
                   or collection in ('providers', 'provider_accesses')]
        if collection != 'providers':
            assert prior == [row for row in current if row in prior], collection
    assert [row for row in before['credentials'] if row['credential_id'] == 'credential-a'] == \
           [row for row in after['credentials'] if row['credential_id'] == 'credential-a']
    assert [row for row in before['offerings'] if row['offering_id'] == 'alpha-b'] == \
           [row for row in after['offerings'] if row['offering_id'] == 'alpha-b']


def test_explicitly_disabled_model_is_not_re_granted_on_refresh(subscription):
    first = subscription.refresh()
    document = copy.deepcopy(first.document)
    credential = _codex_credential(document)
    grants = credential['authorization']['codex_account_grants'][FINGERPRINT]
    credential['authorization']['codex_account_grants'][FINGERPRINT] = [
        row for row in grants if row['model_id'] != 'gpt-6.1-terra']
    offering = _offering(document, 'gpt-6.1-terra')
    offering['enabled'] = False
    document['revocation_history'] = [{
        'credential_id': credential['credential_id'],
        'creator_id': 'openai', 'model_id': 'gpt-6.1-terra',
        'model_revoked': True, 'excluded_wire_model_ids': [],
    }]
    current = subscription.repo.compare_and_swap(
        subscription.boundary, document, expected_revision=first.revision)

    authority = subscription.refresh()
    after = authority.document
    disabled = _offering(after, 'gpt-6.1-terra')
    scoped = _codex_credential(after)['authorization']['codex_account_grants'][FINGERPRINT]
    assert disabled['enabled'] is False
    assert all(row['model_id'] != 'gpt-6.1-terra' for row in scoped)
    assert not compile_candidates(
        after, NativeModelSelection(ModelRef('openai', 'gpt-6.1-terra'), None, 'oauth_codex'))
    assert current.revision == authority.revision, 'an unchanged catalog must not rewrite owner disables'


def test_login_completion_refreshes_before_provider_ready_and_does_not_wake_worker():
    events = []

    def provision(*_args, **_kwargs):
        events.append('static-provision')
        return True

    def refresh(boundary, provider):
        events.append('catalog-refresh')
        assert boundary.owner_user_id == 1
        assert provider == 'codex'
        return {'ok': True}

    def status(*_args, **_kwargs):
        events.append('provider-ready')
        return {'provider_ready': True}

    with mock.patch.object(_exchange, '_update_active_flow', return_value=True), \
         mock.patch.object(_exchange, 'audit_log'), \
         mock.patch('lib.oauth.outbound.provision_oauth_provider', side_effect=provision), \
         mock.patch('lib.provider.subscription_catalog.refresh_subscription_catalog',
                    side_effect=refresh) as catalog_refresh, \
         mock.patch('lib.oauth.codex_catalog.trigger_codex_catalog_refresh',
                    side_effect=AssertionError('background wake replaced connect completion')), \
         mock.patch('lib.oauth.outbound.managed_oauth_provider_status', side_effect=status):
        result = _exchange._finalize_login_success(
            'codex', {'email': 'owner@example.test'}, flow_id='flow-1', owner_user_id=1)

    assert result['ok'] is True
    assert result['provider_ready'] is True
    assert events == ['static-provision', 'catalog-refresh', 'provider-ready']
    catalog_refresh.assert_called_once()


def test_cold_start_status_route_projects_new_models_enabled(subscription, monkeypatch):
    """One Settings-opening status read settles the catalog before projection.

    The route is the first-frame boundary: its refresh runs before the status
    projection, so the returned model ids already contain newly discovered
    supply and the admitted offerings are enabled/granted. A static-table
    response followed by a later background poll fails the first assertion.
    """
    from quart import Quart, g
    import routes.api_v1.oauth as oauth_route

    # The fixture returns the Codex token for every provider; keep the
    # all-subscription refresh scoped to the one connected provider.
    monkeypatch.setattr(
        'lib.oauth.token_store.load_token',
        lambda name: subscription.token if name == 'codex' else {})

    before = outbound.managed_oauth_provider_status(
        'codex', owner_user_id=1, repository=subscription.repo)
    assert set(NEW_MODELS).isdisjoint(before['model_ids'])

    def get_status(*_args, **_kwargs):
        return outbound.managed_oauth_provider_status(
            'codex', owner_user_id=1, repository=subscription.repo)

    app = Quart(__name__)
    app.register_blueprint(oauth_route.api_v1_oauth_bp)

    @app.before_request
    async def _principal():
        from lib.api_keys._context import local_admin_context
        from routes.api_v1.auth import _stamp_principal
        g.auth_ctx = local_admin_context()
        _stamp_principal()

    with mock.patch('lib.oauth.plan_accounts.refresh_plan_supplies', return_value={}), \
         mock.patch.object(oauth_route, '_reconcile_oauth_throttled', return_value=None), \
         mock.patch.object(oauth_route, '_with_egress_state',
                           side_effect=lambda status, *_: status), \
         mock.patch.object(oauth_route, '_with_quota_state',
                           side_effect=lambda status, *_: status), \
         mock.patch('lib.oauth.token_store.token_snapshot',
                    side_effect=lambda: nullcontext()), \
         mock.patch('lib.oauth.manager.get_oauth_status', side_effect=get_status):

        async def go():
            client = app.test_client()
            response = await client.get('/api/v1/oauth/status?provider=codex')
            assert response.status_code == 200, await response.get_data(as_text=True)
            return await response.get_json()

        payload = asyncio.run(go())

    assert payload['ok'] is True
    assert set(NEW_MODELS) <= set(payload['model_ids'])
    document = subscription.repo.get(subscription.boundary).document
    scoped = _codex_credential(document)['authorization'].get(
        'codex_account_grants', {}).get(FINGERPRINT, [])
    for model_id in NEW_MODELS:
        offering = _offering(document, model_id)
        assert offering['enabled'] is True
        assert offering['identity_state'] == 'confirmed'
        assert {'creator_id': 'openai', 'model_id': model_id,
                'wire_model_id': model_id} in scoped


def test_settings_status_refreshes_all_subscription_catalogs():
    from quart import Quart, g
    import routes.api_v1.oauth as oauth_route

    events = []

    def refresh(boundary):
        events.append(('refresh', boundary.owner_user_id))
        return {'ok': True}

    def get_status(*_args, **_kwargs):
        events.append(('status',))
        return {'authenticated': True}

    def refresh_plans(boundary):
        events.append(('plan-supply', boundary.owner_user_id))
        return {}

    app = Quart(__name__)
    app.register_blueprint(oauth_route.api_v1_oauth_bp)

    @app.before_request
    async def _principal():
        from lib.api_keys._context import local_admin_context
        from routes.api_v1.auth import _stamp_principal
        g.auth_ctx = local_admin_context()
        _stamp_principal()

    with mock.patch('lib.provider.subscription_catalog.refresh_subscription_catalogs',
                    side_effect=refresh) as catalog_refresh, \
         mock.patch('lib.oauth.plan_accounts.refresh_plan_supplies',
                    side_effect=refresh_plans) as plan_supply, \
         mock.patch.object(oauth_route, '_reconcile_oauth_throttled', return_value=None), \
         mock.patch.object(oauth_route, '_with_egress_state', side_effect=lambda status, *_: status), \
         mock.patch.object(oauth_route, '_with_quota_state', side_effect=lambda status, *_: status), \
         mock.patch('lib.oauth.token_store.token_snapshot', side_effect=lambda: nullcontext()), \
         mock.patch('lib.oauth.manager.get_oauth_status', side_effect=get_status):

        async def go():
            client = app.test_client()
            codex_response = await client.get('/api/v1/oauth/status?provider=codex')
            assert codex_response.status_code == 200, await codex_response.get_data(as_text=True)
            events.append(('kimi-request',))
            kimi_response = await client.get('/api/v1/oauth/status?provider=kimi')
            assert kimi_response.status_code == 200, await kimi_response.get_data(as_text=True)

        asyncio.run(go())

    assert events[:3] == [('refresh', 1), ('plan-supply', 1), ('status',)]
    assert catalog_refresh.call_count == 1
    assert plan_supply.call_count == 1
    assert events[-2:] == [('kimi-request',), ('status',)]
