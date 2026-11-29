"""Native candidate traversal matches the Python generator exactly."""
from __future__ import annotations

import copy
import time

import pytest

from lib.model_routing import ModelRef, NativeModelSelection, ProviderOfferingRef
from lib.model_routing import candidate_compiler as compiler
from lib.model_routing.candidate_compiler import RoutePolicy
from lib.model_routing.health import HealthTarget, RouteHealthRegistry
from lib.model_routing.selection_resolution import _indexes
from tests.model_routing.test_model_routing_contract import _full_document
from tests.support.model_registration import complete_registration

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(compiler._native is None,
                       reason='native model-routing extension absent'),
]


def _document():
    return complete_registration(_full_document())


def _indexes_for(document):
    return _indexes(document)


def _account_document():
    document = _document()
    document['creators'][0]['creator_id'] = 'openai'
    for ref in document['models'] + [row['model'] for row in document['offerings']]:
        ref['creator_id'] = 'openai'
    document['providers'][0]['provider_id'] = 'oauth_codex'
    document['provider_accesses'][0]['provider_id'] = 'oauth_codex'
    document['credentials'][1]['enabled'] = False
    document['credentials'][1]['authorization']['models'] = []
    document['connections'][0].update(
        protocol='openai_responses', responses_profile='codex',
        base_url='https://chatgpt.com/backend-api/codex')
    credential = document['credentials'][0]
    credential['kind'] = 'oauth'
    credential['secret_reference'] = 'browser-ref'
    credential['authorization'].update(models=[], codex_account_grants={
        'a' * 64: [{'creator_id': 'openai', 'model_id': 'alpha',
                  'wire_model_id': 'alpha-wire-a'}],
        'b' * 64: [{'creator_id': 'openai', 'model_id': 'alpha',
                  'wire_model_id': 'alpha-wire-a'}],
    })
    document['subscription_accounts'] = [
        {'provider': 'codex', 'account_id': 'oa_' + 'a' * 32, 'subject_fingerprint': 'a' * 64,
         'expires_at': 9_999_999_999, 'is_default': True, 'method': 'browser',
         'secret_reference': 'oauth_' + 'a' * 32, 'alias': '', 'credential_id': ''},
        {'provider': 'codex', 'account_id': 'oa_' + 'b' * 32, 'subject_fingerprint': 'b' * 64,
         'expires_at': 9_999_999_999, 'is_default': False, 'method': 'browser',
         'secret_reference': 'oauth_' + 'b' * 32, 'alias': '', 'credential_id': ''},
    ]
    return document


SEL_ALPHA = NativeModelSelection(ModelRef('creator', 'alpha'), None, 'provider-a')
SEL_PROVIDER = NativeModelSelection(
    None, ProviderOfferingRef('provider-a', 'alpha-a'), 'provider-a')


def _compare(document, selection, *, health=None, account_quota=None, **kwargs):
    idx = _indexes_for(document)
    native_rejections = {} if kwargs.pop('rejections', False) else None
    oracle_rejections = {} if native_rejections is not None else None
    native = list(compiler._iter_candidates(
        idx, selection, health=health, account_quota=account_quota,
        rejections=native_rejections, **kwargs))
    oracle = list(compiler._python_iter_candidates(
        idx, selection, health=health, account_quota=account_quota,
        rejections=oracle_rejections, **kwargs))
    assert native == oracle
    assert native_rejections == oracle_rejections
    return native


@pytest.mark.parametrize('selection', [
    SEL_ALPHA, SEL_PROVIDER,
    NativeModelSelection(ModelRef('creator', 'beta'), None, ''),
])
@pytest.mark.parametrize('policy', [
    RoutePolicy(),
    RoutePolicy(required_capabilities=frozenset({'text'}), required_context=150_000),
    RoutePolicy(required_protocols=frozenset({'openai'})),
    RoutePolicy(cache_affinity_connection_id='connection-a'),
    RoutePolicy(max_input_price=1.0, max_output_price=2.0, price_currency='USD'),
])
def test_native_traversal_matches_python(selection, policy):
    _compare(_document(), selection, policy=policy, rejections=True)


@pytest.mark.parametrize('exclusions', [
    {'excluded_deployment_ids': ['alpha-a-1']},
    {'excluded_connection_ids': ['connection-a']},
    {'excluded_credential_ids': ['credential-a']},
    {'excluded_deployment_ids': ['alpha-a-1'],
     'excluded_connection_ids': ['connection-a'],
     'excluded_credential_ids': ['credential-a']},
])
def test_exclusions_and_witness_match_python(exclusions):
    _compare(_document(), SEL_ALPHA, rejections=True, **exclusions)
    _compare(_document(), SEL_ALPHA, one_authorization_witness=True,
             rejections=True, **exclusions)


def test_health_admission_matches_python():
    health = RouteHealthRegistry(clock=lambda: 100.0)
    health.record_failure(
        HealthTarget('deployment', 'alpha-a-1'), reason='timeout', cooldown_seconds=60)
    health.record_failure(
        HealthTarget('credential', 'credential-b'), reason='rejected', cooldown_seconds=60)
    _compare(_document(), SEL_ALPHA, health=health, rejections=True)


def test_account_quota_and_rotation_match_python():
    document = _account_document()
    selection = NativeModelSelection(
        None, ProviderOfferingRef('oauth_codex', 'alpha-a'), 'oauth_codex')
    quota = {'oa_' + 'b' * 32: {'captured_at': time.time() + 1000, 'primary': {
        'window_minutes': 60, 'used_percent': 100}}}
    candidates = _compare(document, selection, account_quota=quota, rejections=True)
    assert [c.subscription_account_id for c in candidates] == ['oa_' + 'a' * 32]


def test_health_rejection_and_quota_rejection_are_counted():
    document = _account_document()
    selection = NativeModelSelection(
        None, ProviderOfferingRef('oauth_codex', 'alpha-a'), 'oauth_codex')
    health = RouteHealthRegistry(clock=lambda: 100.0)
    health.record_failure(
        HealthTarget('subscription_account', 'oa_' + 'a' * 32, 'oauth_codex'),
        reason='quota', cooldown_seconds=60)
    _compare(document, selection, health=health, rejections=True)
