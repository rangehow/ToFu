"""Native candidate eligibility helpers match the Python oracle."""
from __future__ import annotations

import pytest

from lib.model_routing import candidate_compiler as compiler
from lib.model_routing.candidate_compiler import RoutePolicy

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(compiler._native is None,
                       reason='native model-routing extension absent'),
]


@pytest.mark.parametrize('snapshot', [
    None,
    {},
    {'captured_at': 1000},
    {'captured_at': 1000, 'primary': {'used_percent': 89.9}},
    {'captured_at': 1000, 'primary': {'used_percent': 90}},
    {'captured_at': 1000, 'primary': {'used_percent': 100}},
    {'captured_at': 1000, 'primary': {'used_percent': '95'}},
    {'captured_at': 1000, 'primary': {'used_percent': None}},
    {'captured_at': 1000, 'primary': {'resets_at': 900, 'used_percent': 100}},
    {'captured_at': 1000, 'primary': {'resets_at': 1100, 'used_percent': 100}},
    {'captured_at': 1000, 'window_minutes': 1, 'primary': {'used_percent': 100}},
    {'captured_at': 900, 'window_minutes': 1, 'primary': {'used_percent': 100}},
    {'captured_at': 1000, 'window_minutes': 60,
     'primary': {'window_minutes': 1, 'used_percent': 100}},
    {'captured_at': 1000, 'secondary': {'window_minutes': 60, 'used_percent': 92}},
    {'captured_at': 1000, 'windows': [
        {'window_minutes': 60, 'used_percent': 10},
        {'window_minutes': 60, 'used_percent': 100},
    ]},
    {'captured_at': 1000, 'windows': 'not-a-list',
     'primary': {'used_percent': 50}},
])
@pytest.mark.parametrize('now', [1000.0, 1001.0, 5000.0, 1000.0 + 6 * 3600 + 1])
def test_account_quota_rank_matches_python(snapshot, now):
    assert (compiler._account_quota_rank(snapshot, now)
            == compiler._python_account_quota_rank(snapshot, now))


@pytest.mark.parametrize('offering', [
    {},
    {'actual_pricing': None},
    {'actual_pricing': 'not-a-mapping'},
    {'actual_pricing': {}},
    {'actual_pricing': {'currency': 'USD'}},
    {'actual_pricing': {'currency': 'EUR', 'input': 1, 'output': 2}},
    {'actual_pricing': {'currency': None, 'input': None, 'output': None}},
    {'actual_pricing': {'currency': 'usd', 'input': '1.5', 'output': 2}},
    {'actual_pricing': {'currency': 'USD', 'input': 2, 'output': 2}},
])
@pytest.mark.parametrize('max_input,max_output', [
    (None, None), (1.0, None), (None, 1.0), (1.0, 1.0), (3.0, 3.0),
])
@pytest.mark.parametrize('currency', ['USD', 'usd', 'EUR'])
def test_pricing_allowed_matches_python(offering, max_input, max_output, currency):
    policy = RoutePolicy(
        max_input_price=max_input, max_output_price=max_output,
        price_currency=currency)
    assert (compiler._pricing_allowed(offering, policy)
            == compiler._python_pricing_allowed(offering, policy))


def test_eligible_accounts_matches_python(monkeypatch):
    monkeypatch.setattr(compiler.time, 'time', lambda: 1000.0)
    idx = {'document': {'subscription_accounts': [
        {'account_id': 'default', 'provider': 'codex', 'is_default': True,
         'subject_fingerprint': 'fp', 'expires_at': 2000},
        {'account_id': 'b', 'provider': 'codex', 'is_default': False,
         'subject_fingerprint': 'fp', 'expires_at': '2000'},
        {'account_id': 'expired', 'provider': 'codex', 'is_default': True,
         'subject_fingerprint': 'fp', 'expires_at': 500},
        {'account_id': 'other-provider', 'provider': 'other', 'is_default': True,
         'subject_fingerprint': 'fp', 'expires_at': 2000},
        {'account_id': 'missing-expiry', 'provider': 'codex', 'is_default': False,
         'subject_fingerprint': 'fp'},
    ]}}
    for fingerprints in ((), ('fp',), ('other',)):
        assert (compiler._eligible_accounts(idx, fingerprints)
                == compiler._python_eligible_accounts(idx, fingerprints))


def test_pricing_allowed_accepts_a_dict_mapping_only_on_the_native_path():
    class MappingLike(dict):
        pass
    offering = {'actual_pricing': MappingLike(currency='USD', input=1)}
    policy = RoutePolicy(max_input_price=1.0)
    assert (compiler._pricing_allowed(offering, policy)
            == compiler._python_pricing_allowed(offering, policy))
