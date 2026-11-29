"""All subscription logins publish a last-good static cold-start catalog."""
from __future__ import annotations

import copy
import json
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

import pytest

from lib.model_routing import OwnerBoundary, empty_document, normalize_document
from lib.oauth import codex_catalog, outbound
from lib.provider import subscription_catalog
from lib.provider.provider_template_recipes import (
    load_provider_templates,
    normalize_provider_template,
)
from lib.model_routing.model_defaults import official_model_directory

pytestmark = pytest.mark.unit


@pytest.fixture
def isolated(tmp_path, monkeypatch):
    boundary = OwnerBoundary.create(7, 'tenant-a')

    def path(*parts):
        return str(tmp_path.joinpath(*parts))

    monkeypatch.setattr(subscription_catalog, 'config_path', path)
    return boundary, tmp_path, path


class _Response:
    status_code = 200
    headers = {}

    def __init__(self, payload):
        self.content = json.dumps(payload).encode()
        self._payload = payload

    def json(self):
        return self._payload


@pytest.mark.parametrize('provider', ['claude', 'codex', 'kimi'])
def test_last_good_catalog_replaces_static_login_roster(isolated, monkeypatch, provider):
    boundary, _tmp, _path = isolated
    other = OwnerBoundary.create(8, 'tenant-a')
    fresh = f'{provider}-fresh-model'
    cache_path = str(_tmp / 'catalog.json')
    monkeypatch.setattr(codex_catalog, '_cache_path', lambda: cache_path)
    subscription_catalog.save_last_good(
        boundary, provider,
        [{'model_id': fresh, 'capabilities': ['text', 'vision']}],
        source='https://provider.example/v1/models',
        path=cache_path + '.static.json' if provider == 'codex' else None)
    monkeypatch.setattr(codex_catalog, 'cached_codex_provider_models', lambda: [])
    monkeypatch.setattr('lib.provider.provider_template_recipes.load_provider_templates',
                        lambda: [{'key': 'kimi_code', 'category': 'subscription',
                                  'base_url': 'https://api.kimi.com/coding/v1',
                                  'subscription': {'key_console_url': 'https://www.kimi.com/code/console'},
                                  'offering_recipes': [{'model_id': 'kimi-old'}]}])

    current = outbound._managed_oauth_entry(provider, boundary=boundary)
    stale = outbound._managed_oauth_entry(provider, boundary=other)
    assert fresh in {row['model_id'] for row in current['models']}
    assert {row['model_id'] for row in current['models']} == {fresh}
    if provider == 'codex':
        assert 'gpt-5.5' in {row['model_id'] for row in stale['models']}
    elif provider == 'claude':
        assert 'claude-opus-5' in {row['model_id'] for row in stale['models']}
    else:
        assert 'kimi-old' in {row['model_id'] for row in stale['models']}


@pytest.mark.parametrize('provider', ['claude', 'kimi'])
def test_provider_models_are_fetched_and_saved_after_login(isolated, monkeypatch, provider):
    boundary, _tmp, _path = isolated
    requests = []

    def resolve(provider_name, _body, _headers, *, user_id, **_kwargs):
        assert provider_name == provider
        assert user_id == str(boundary.owner_user_id)
        return 'live-token', {}, {}

    def http_get(url, **kwargs):
        requests.append((url, dict(kwargs['headers'])))
        return _Response({'data': [
            {'id': f'{provider}-new', 'display_name': f'{provider} new'},
            {'id': f'{provider}-second'},
        ]})

    monkeypatch.setattr('lib.oauth.token_store.load_token',
                        lambda _provider: {'access_token': 'stored-token'})
    monkeypatch.setattr(outbound, 'resolve_oauth_request', resolve)
    monkeypatch.setattr('lib.desktop.egress.route_request',
                        lambda *args, **kwargs: 'direct')
    monkeypatch.setattr('lib.oauth.http.http_get', http_get)
    with mock.patch.object(outbound, 'provision_oauth_provider', return_value=True) as provision:
        result = subscription_catalog.refresh_subscription_catalog(boundary, provider)
    assert result['ok'], result
    assert [row['model_id'] for row in subscription_catalog.load_last_good(boundary, provider)] == [
        f'{provider}-new', f'{provider}-second']
    assert requests[0][0].endswith('/models')
    if provider == 'claude':
        assert requests[0][1]['anthropic-version'] == '2023-06-01'
        assert requests[0][1]['x-api-key'] == 'live-token'
    else:
        assert requests[0][1]['Authorization'] == 'Bearer live-token'
    provision.assert_called_once_with(
        provider, owner_user_id=boundary.owner_user_id,
        tenant_id=boundary.tenant_id)


def test_settings_open_refreshes_every_authenticated_subscription(isolated, monkeypatch):
    boundary, _tmp, _path = isolated
    calls = []
    monkeypatch.setattr('lib.oauth.token_store.load_token',
                        lambda _provider: {'access_token': 'stored-token'})
    monkeypatch.setattr(subscription_catalog, 'refresh_subscription_catalog',
                        lambda owner, provider: calls.append(provider) or {'ok': True})
    result = subscription_catalog.refresh_subscription_catalogs(boundary)
    assert result['ok'] is True
    assert calls == list(outbound.OAUTH_PROVIDERS)


def test_probe_catalog_overwrites_authored_subscription_template(isolated, monkeypatch):
    boundary, tmp_path, path = isolated
    authored = {
        'key': 'plan-fixture', 'name': 'Plan Fixture', 'brand': 'generic',
        'category': 'subscription', 'catalog_mode': 'curated',
        'base_url': 'https://plan.example/v1',
        'subscription': {'key_console_url': 'https://plan.example/console'},
        'offering_recipes': [{'model_id': 'old-plan-model'}],
    }
    monkeypatch.setattr('lib.provider.provider_template_recipes.load_provider_templates',
                        lambda: [normalize_provider_template(authored)])
    saved = subscription_catalog.record_probe_catalog(
        boundary, 'https://plan.example/v1',
        [{'model_id': 'fresh-plan-model', 'capabilities': ['text'],
          'api_faces': ['chat.completions']}])
    assert saved['ok'] is True
    stored = json.loads(Path(path('provider_templates', 'plan-fixture.json')).read_text())
    normalized = normalize_provider_template(stored)
    assert [row['model_id'] for row in normalized['offering_recipes']] == ['fresh-plan-model']
    assert normalized['base_url'] == authored['base_url']
    assert normalized['subscription'] == authored['subscription']
    assert 'api_key' not in json.dumps(stored)
    assert str(tmp_path) in path('provider_templates', 'plan-fixture.json')


def test_probe_catalog_never_materials_an_undeclared_listing(isolated, monkeypatch):
    boundary, _tmp, path = isolated
    authored = {
        'key': 'plan-fixture', 'name': 'Plan Fixture', 'brand': 'generic',
        'category': 'subscription', 'catalog_mode': 'curated',
        'base_url': 'https://plan.example/v1',
        'subscription': {'key_console_url': 'https://plan.example/console'},
        'offering_recipes': [{'model_id': 'old-plan-model'}],
    }
    monkeypatch.setattr('lib.provider.provider_template_recipes.load_provider_templates',
                        lambda: [normalize_provider_template(authored)])
    # Capabilities discovery inferred from the id are not a declaration.
    saved = subscription_catalog.record_probe_catalog(
        boundary, 'https://plan.example/v1',
        [{'model_id': 'wan3.0-video', 'capabilities': ['text']}])
    assert saved == {'ok': False, 'skipped': 'undeclared_listing'}
    assert not Path(path('provider_templates', 'plan-fixture.json')).exists()


def test_non_codex_new_supply_is_enabled_and_explicit_off_survives(isolated, monkeypatch):
    from lib.model_routing import InMemoryModelRoutingRepository

    boundary, _tmp, _path = isolated
    repo = InMemoryModelRoutingRepository()
    directory = official_model_directory(load_provider_templates())
    document = empty_document()
    document['creators'] = [{'creator_id': 'anthropic', 'name': 'Anthropic'}]
    document['models'] = [copy.deepcopy(row) for row in directory
                          if row['creator_id'] == 'anthropic'
                          and row['model_id'] in {'claude-sonnet-5', 'claude-opus-5'}]
    repo.compare_and_swap(boundary, normalize_document(document), expected_revision=0)

    rows = [{'model_id': 'claude-sonnet-5', 'capabilities': ['text', 'vision', 'thinking']}]
    monkeypatch.setattr(subscription_catalog, 'load_last_good',
                        lambda _boundary, _provider, **_kwargs: copy.deepcopy(rows))
    monkeypatch.setattr('lib.llm_dispatch.reset_dispatcher', lambda: None)
    assert outbound.provision_oauth_provider(
        'claude', owner_user_id=boundary.owner_user_id,
        tenant_id=boundary.tenant_id, repository=repo)

    rows.append({'model_id': 'claude-opus-5',
                 'capabilities': ['text', 'vision', 'thinking']})
    assert outbound.provision_oauth_provider(
        'claude', owner_user_id=boundary.owner_user_id,
        tenant_id=boundary.tenant_id, repository=repo)
    after = repo.get(boundary).document
    access = {row['provider_access_id'] for row in after['provider_accesses']
              if row['provider_id'] == 'oauth_claude'}
    credential = next(row for row in after['credentials']
                      if row['provider_access_id'] in access)
    granted = {(row['creator_id'], row['model_id'])
               for row in credential['authorization']['models']}
    assert ('anthropic', 'claude-sonnet-5') in granted
    assert ('anthropic', 'claude-opus-5') in granted
    offering = next(row for row in after['offerings']
                    if (row.get('model') or {}).get('model_id') == 'claude-opus-5')
    assert offering['enabled'] is True

    disabled = copy.deepcopy(after)
    next(row for row in disabled['offerings']
         if row['offering_id'] == offering['offering_id'])['enabled'] = False
    disabled['credentials'] = [
        {**row, 'authorization': {**row['authorization'],
                                  'models': [grant for grant in row['authorization']['models']
                                             if grant['model_id'] != 'claude-opus-5']}}
        if row['credential_id'] == credential['credential_id'] else row
        for row in disabled['credentials']]
    disabled['revocation_history'] = [{
        'credential_id': credential['credential_id'], 'creator_id': 'anthropic',
        'model_id': 'claude-opus-5', 'model_revoked': True,
        'excluded_wire_model_ids': [],
    }]
    current = repo.compare_and_swap(boundary, disabled,
                                    expected_revision=repo.get(boundary).revision)
    outbound.provision_oauth_provider(
        'claude', owner_user_id=boundary.owner_user_id,
        tenant_id=boundary.tenant_id, repository=repo)
    final = repo.get(boundary).document
    final_credential = next(row for row in final['credentials']
                            if row['credential_id'] == credential['credential_id'])
    assert all(grant['model_id'] != 'claude-opus-5'
               for grant in final_credential['authorization']['models'])
    assert current.revision <= repo.get(boundary).revision
