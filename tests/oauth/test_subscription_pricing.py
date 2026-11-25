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
            ('tencent_coding_plan', ['Lite', 'Pro']),
            ('codex', ['Plus', 'Pro 100', 'Pro 200', 'Pro 500']),
            ('claude', ['Pro', 'Max', 'Ultra']),
            ('kimi', ['Plus', 'Pro', 'Max', 'Ultra'])]:
        state = pricing.subscription_price(provider, 7.0)
        assert state['status'] == 'ambiguous'
        assert state['missing'] == pricing.MISSING_TIER_UNKNOWN
        assert [tier['name'] for tier in state['tiers']] == names
        assert 'selected' not in state


def test_unpublished_plan_stays_unknown(monkeypatch):
    _rate(monkeypatch)

    state = pricing.subscription_price('glm-coding-plan', 7.0)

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


def test_owner_selected_tier_uses_that_tier_and_the_stored_source(monkeypatch):
    _rate(monkeypatch)

    state = pricing.subscription_price(
        'opencode_go', 7.0, selected_tier='Go Plus')

    assert state['status'] == 'known'
    assert state['selectionSource'] == 'owner'
    assert state['selected']['name'] == 'Go Plus'
    assert state['selected']['amountUsd'] == 40.0
    assert state['selected']['sourceUrl'].startswith('https://')


def test_explicit_clear_stays_unranked(monkeypatch):
    _rate(monkeypatch)

    state = pricing.subscription_price('opencode_go', 7.0, cleared=True)

    assert state['status'] == 'unknown'
    assert state['missing'] == pricing.MISSING_TIER_CLEARED
    assert 'selected' not in state


def test_unknown_selected_tier_never_borrows_a_price(monkeypatch):
    _rate(monkeypatch)

    state = pricing.subscription_price(
        'opencode_go', 7.0, selected_tier='Not a published tier')

    assert state['status'] == 'unknown'
    assert state['missing'] == pricing.MISSING_TIER_SELECTION_INVALID
    assert state['selectedTier'] == 'Not a published tier'
    assert 'selected' not in state


def test_projection_ranks_an_owner_selected_multi_tier_plan(monkeypatch):
    _rate(monkeypatch)

    projection = pricing.build_subscription_pricing(
        [{'provider': 'opencode_go', 'account_count': 2}],
        selections={'opencode_go': 'Go Plus'})
    row = projection['providers']['opencode_go']

    assert row['status'] == 'known'
    assert row['selectionSource'] == 'owner'
    assert row['selected']['name'] == 'Go Plus'
    assert row['accountCount'] == 2
    assert row['monthlyPriceUsd'] == 80.0


def test_projection_keeps_the_owner_choice_over_a_provider_claim(monkeypatch):
    _rate(monkeypatch)

    projection = pricing.build_subscription_pricing(
        [{'provider': 'codex', 'account_count': 1}],
        selections={'codex': 'Pro 200'},
        detected={'codex': {'tier': 'Plus',
                            'basis': 'Codex token chatgpt_plan_type=plus'}})
    row = projection['providers']['codex']

    assert row['selectionSource'] == 'owner'
    assert row['selected']['name'] == 'Pro 200'
    assert 'selectionBasis' not in row


def test_projection_adopts_a_provider_claim_only_when_it_names_one_tier(monkeypatch):
    _rate(monkeypatch)

    projection = pricing.build_subscription_pricing(
        [{'provider': 'codex', 'account_count': 1}],
        detected={'codex': {'tier': 'Plus',
                            'basis': 'Codex token chatgpt_plan_type=plus'}})
    row = projection['providers']['codex']

    assert row['status'] == 'known'
    assert row['selectionSource'] == 'provider'
    assert row['selected']['name'] == 'Plus'
    assert row['selectionBasis'] == 'Codex token chatgpt_plan_type=plus'


def test_an_explicit_clear_suppresses_a_provider_claim(monkeypatch):
    _rate(monkeypatch)

    projection = pricing.build_subscription_pricing(
        [{'provider': 'codex', 'account_count': 1}],
        selections={'codex': None},
        detected={'codex': {'tier': 'Plus',
                            'basis': 'Codex token chatgpt_plan_type=plus'}})
    row = projection['providers']['codex']

    assert row['status'] == 'unknown'
    assert row['missing'] == pricing.MISSING_TIER_CLEARED
    assert 'selected' not in row
    assert 'selectionBasis' not in row


def test_projection_reports_an_ambiguous_provider_claim_without_ranking(monkeypatch):
    _rate(monkeypatch)

    projection = pricing.build_subscription_pricing(
        [{'provider': 'codex', 'account_count': 1}],
        detected={'codex': {'tier': None,
                            'note': 'plan_type=pro matches three Pro tiers'}})
    row = projection['providers']['codex']

    assert row['status'] == 'ambiguous'
    assert row['missing'] == pricing.MISSING_TIER_UNKNOWN
    assert row['detectionNote'] == 'plan_type=pro matches three Pro tiers'
    assert 'selected' not in row


def test_codex_plus_is_adopted_only_for_one_connected_account(monkeypatch):
    from lib.oauth import subscription_tiers as tiers

    monkeypatch.setattr('lib.oauth.token_store.load_token',
                        lambda provider: {'plan_type': 'plus'})

    assert tiers.detect_tiers([
        {'provider': 'codex', 'connected': True, 'account_count': 1}
    ]) == {'codex': {'tier': 'Plus',
                     'basis': 'Codex token chatgpt_plan_type=plus'}}
    assert tiers.detect_tiers([
        {'provider': 'codex', 'connected': True, 'account_count': 2}
    ]) == {}


def test_codex_pro_claim_is_undecidable_and_never_infers_from_quota(monkeypatch):
    from lib.oauth import subscription_tiers as tiers

    monkeypatch.setattr('lib.oauth.token_store.load_token',
                        lambda provider: {'plan_type': 'pro'})

    detected = tiers.detect_tiers([
        {'provider': 'codex', 'connected': True, 'account_count': 1,
         'quota': {'used': 42}}
    ])

    assert detected['codex']['tier'] is None
    assert 'Pro 100' in detected['codex']['note']
    assert 'Pro 200' in detected['codex']['note']
    assert 'Pro 500' in detected['codex']['note']
    assert '42' not in detected['codex']['note']


def test_catalog_covers_codex_claude_and_kimi_with_official_prices():
    expected = {
        'codex': [('Plus', 20.0, 'USD'), ('Pro 100', 100.0, 'USD'),
                  ('Pro 200', 200.0, 'USD'), ('Pro 500', 500.0, 'USD')],
        'claude': [('Pro', 20.0, 'USD'), ('Max', 100.0, 'USD'),
                   ('Ultra', 200.0, 'USD')],
        'kimi': [('Plus', 99.0, 'CNY'), ('Pro', 199.0, 'CNY'),
                 ('Max', 699.0, 'CNY'), ('Ultra', 1399.0, 'CNY')],
    }
    for provider, tiers in expected.items():
        rows = pricing.SUBSCRIPTION_PRICES[provider]
        assert [(row.name, row.amount, row.currency) for row in rows] == tiers
        assert all(row.source_url.startswith('https://') for row in rows)
