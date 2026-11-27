"""The ChatGPT/Codex plan is used directly as subscription supply.

OpenAI's ChatGPT plan includes a Codex usage allowance, not an OpenAI Platform
API credit: API-key sessions bill separately.  These specifications pin the
boundary Tofu implements: the stored ChatGPT OAuth bearer reaches the Codex
backend (never ``api.openai.com``), a missing login is an explicit typed
failure, and an unreadable quota stays unknown instead of becoming zero.
"""
from __future__ import annotations

from unittest import mock

import pytest

from lib.llm.llm_errors import SubscriptionLoginRequiredError
from lib.model_routing import InMemoryModelRoutingRepository, OwnerBoundary
from lib.oauth import outbound
from lib.oauth.codex import CODEX_OAUTH_CONFIG
from lib.subscription_quota import parse_codex_usage_payload

pytestmark = pytest.mark.unit


def test_codex_subscription_transport_is_the_codex_backend_not_platform_api():
    # The subscription bearer is accepted only by the ChatGPT Codex backend.
    # Platform API access needs a Platform key, so pointing this provider at
    # ``api.openai.com`` would silently turn a working login into 401/403.
    assert CODEX_OAUTH_CONFIG['api_base'] == 'https://chatgpt.com/backend-api/codex'
    assert 'api.openai.com' not in CODEX_OAUTH_CONFIG['api_base']


def test_managed_codex_provider_is_oauth_supply_without_api_key():
    model = {'model_id': 'gpt-6-astra',
             'capabilities': ['text', 'vision', 'thinking']}
    repository = InMemoryModelRoutingRepository()
    boundary = OwnerBoundary.create(41)
    with mock.patch('lib.oauth.codex_catalog.cached_codex_provider_models',
                    return_value=[dict(model)]), \
         mock.patch('lib.oauth.codex_version.codex_client_version',
                    return_value='0.171.0'), \
         mock.patch('lib.oauth.token_store.load_token', return_value=None), \
         mock.patch('lib.llm_dispatch.reset_dispatcher', lambda: None):
        assert outbound.provision_oauth_provider(
            'codex', owner_user_id=boundary.owner_user_id,
            repository=repository)

    document = repository.get(boundary).document
    access = next(row for row in document['provider_accesses']
                  if row['provider_id'] == 'oauth_codex')
    connection = next(row for row in document['connections']
                      if row['provider_access_id'] == access['provider_access_id'])
    credential = next(row for row in document['credentials']
                      if row['provider_access_id'] == access['provider_access_id'])
    assert connection['base_url'] == 'https://chatgpt.com/backend-api/codex'
    assert connection['protocol'] == 'openai_responses'
    assert credential['kind'] == 'oauth'
    # The managed OAuth provider carries no API-key credential: its supply is
    # the browser/device login, not a pasted API key.
    assert [row['kind'] for row in document['credentials']
            if row['provider_access_id'] == access['provider_access_id']] == ['oauth']


def test_missing_codex_login_is_typed_and_actionable():
    with mock.patch('lib.oauth.codex.codex_get_valid_token_snapshot',
                    return_value=None):
        with pytest.raises(SubscriptionLoginRequiredError) as caught:
            outbound.resolve_oauth_request(
                'codex', {'model': 'gpt-6-astra'}, None)
    assert 'not logged in' in str(caught.value)
    assert 'OAuth token' in str(caught.value)


def test_unauthenticated_status_never_claims_a_zero_quota():
    from routes.api_v1.oauth import _with_quota_state

    status = {'authenticated': False, 'provider': 'codex'}
    assert _with_quota_state(status, 'codex') == status


def test_authenticated_codex_without_a_reading_stays_unknown_not_zero(monkeypatch):
    from routes.api_v1.oauth import _with_quota_state

    monkeypatch.setattr('lib.subscription_quota.latest_subscription_quota',
                        lambda *a, **k: None)
    monkeypatch.setattr(
        'lib.oauth.codex_usage.codex_usage_reset_status',
        lambda **k: {'state': 'unknown', 'available_count': None,
                     'source': 'codex_usage_api', 'captured_at': None,
                     'stale': False, 'refreshing': False,
                     'reason': 'status_unavailable'})
    status = _with_quota_state({'authenticated': True}, 'codex', '1')
    assert 'quota' not in status
    assert status['reset_offer']['state'] == 'unknown'
    assert status['reset_offer']['available_count'] is None


def test_codex_usage_shape_drift_is_unknown_not_zero():
    assert parse_codex_usage_payload({'plan_type': 'pro'}) is None
    snapshot = parse_codex_usage_payload({
        'plan_type': 'pro',
        'rate_limit': {
            'primary_window': {
                'used_percent': 3,
                'limit_window_seconds': 604800,
                'reset_at': 1796277452,
            },
        },
    }, now=1795713743)
    assert snapshot['primary']['used_percent'] == 3.0
    assert snapshot['primary']['remaining_percent'] == 97.0
    assert snapshot['plan_type'] == 'pro'
