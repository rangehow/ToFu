"""Published subscription prices: unambiguous tiers only, never a guess."""

from __future__ import annotations

import pytest

pytestmark = pytest.mark.unit

from lib.oauth import subscription_pricing as pricing


RATE = {'usdRates': {'CNY': 7.0}, 'exchangeRateSource': 'api',
        'exchangeRateUpdated': 1_700_000_000_000}


def _rate(monkeypatch, value=RATE):
    monkeypatch.setattr('lib.pricing.get_pricing_data', lambda: value)


def test_bailian_pro_is_the_only_published_tier_and_converts_at_the_shared_rate(monkeypatch):
    _rate(monkeypatch)

    state = pricing.subscription_price('bailian_coding_plan', 7.0)

    assert state['status'] == 'known'
    assert state['tiers'][0]['name'] == 'Pro'
    assert state['tiers'][0]['amount'] == 200.0
    assert state['tiers'][0]['currency'] == 'CNY'
    assert state['tiers'][0]['amountUsd'] == pytest.approx(28.571429)
    assert state['selected'] == state['tiers'][0]
    assert 'missing' not in state


def test_ambiguous_tiers_never_choose_a_price(monkeypatch):
    _rate(monkeypatch)

    for provider, names in [
            ('opencode_go', ['Go', 'Go Plus', 'Go Teams']),
            ('tencent_coding_plan', ['Lite', 'Pro'])]:
        state = pricing.subscription_price(provider, 7.0)
        assert state['status'] == 'ambiguous'
        assert state['missing'] == pricing.MISSING_TIER_UNKNOWN
        assert [tier['name'] for tier in state['tiers']] == names
        assert 'selected' not in state


def test_unpublished_plan_stays_unknown(monkeypatch):
    _rate(monkeypatch)

    state = pricing.subscription_price('kimi_code', 7.0)

    assert state == {'status': 'unknown', 'tiers': [],
                     'missing': pricing.MISSING_NOT_PUBLISHED}


def test_missing_exchange_rate_is_explicit_and_never_guessed(monkeypatch):
    _rate(monkeypatch, {'usdRates': {'CNY': None}, 'exchangeRateSource': 'unavailable',
                        'exchangeRateUpdated': 0})

    state = pricing.subscription_price('bailian_coding_plan', None)

    assert state['status'] == 'unknown'
    assert state['missing'] == pricing.MISSING_EXCHANGE_RATE
    assert 'amountUsd' not in state['tiers'][0]


def test_usd_tiers_need_no_exchange_rate(monkeypatch):
    _rate(monkeypatch, {'usdRates': {'CNY': None}, 'exchangeRateSource': 'unavailable',
                        'exchangeRateUpdated': 0})

    state = pricing.subscription_price('opencode_go', None)

    assert state['status'] == 'ambiguous'
    assert [tier['amountUsd'] for tier in state['tiers']] == [10.0, 40.0, 20.0]


def test_projection_carries_account_count_and_the_rate_used(monkeypatch):
    _rate(monkeypatch)

    projection = pricing.build_subscription_pricing([
        {'provider': 'bailian_coding_plan', 'account_count': 2},
        {'provider': 'opencode_go', 'account_count': 2},
        {'provider': 'kimi_code', 'account_count': 0},
    ])

    assert projection['exchangeRate'] == {
        'usdToCny': 7.0, 'source': 'api', 'updatedAt': 1_700_000_000_000}
    bailian = projection['providers']['bailian_coding_plan']
    assert bailian['accountCount'] == 2
    assert bailian['monthlyPriceUsd'] == pytest.approx(57.142858)
    assert 'monthlyPriceUsd' not in projection['providers']['opencode_go']
    assert projection['providers']['kimi_code']['missing'] == pricing.MISSING_NOT_PUBLISHED
    no_account = pricing.build_subscription_pricing([
        {'provider': 'bailian_coding_plan', 'account_count': 0},
    ])['providers']['bailian_coding_plan']
    assert no_account['missing'] == pricing.MISSING_ACCOUNT
    assert 'monthlyPriceUsd' not in no_account


def test_every_published_tier_names_an_official_https_source_and_check_date():
    for provider, tiers in pricing.SUBSCRIPTION_PRICES.items():
        assert tiers, provider
        for tier in tiers:
            assert tier.source_url.startswith('https://')
            assert tier.checked_at == '2026-11-25'
            assert tier.amount > 0
            assert tier.currency in {'USD', 'CNY'}
            assert tier.unit in {'plan', 'member'}
