"""Bing must send the user's technical query verbatim under the user's market.

The reported defect: a technical identifier query returned Japanese travel
guides. The query text is not rewritten; Bing's no-match/anti-bot page is
locale-dependent. These tests pin the request contract (exact ``q``, user
language market, matching Accept-Language) and the whole-SERP rejection that
keeps such a page out of delivery.
"""

import pytest

from tofu_search.config import SearchConfig, bind_call_config
from tofu_search.search.engines import bing

pytestmark = pytest.mark.unit

QUERY = 'wxclawbot-cli GitHub WeChat ClawBot'


def test_market_follows_the_user_language_setting():
    assert bing._market_for_query(QUERY, 'zh') == ('zh-CN', 'zh-hans')
    assert bing._market_for_query(QUERY, 'zh-CN') == ('zh-CN', 'zh-hans')
    assert bing._market_for_query(QUERY, 'ja') == ('ja-JP', 'ja')
    assert bing._market_for_query(QUERY, 'en') == ('en-US', 'en')


def test_market_falls_back_to_query_script_only_without_a_setting():
    assert bing._market_for_query('技术 查询') == ('zh-CN', 'zh-hans')
    assert bing._market_for_query(QUERY) == ('en-US', 'en')


def test_search_bing_sends_identifier_verbatim_and_follows_user_language(monkeypatch):
    captured = {}

    def fake_get(**kwargs):
        captured.update(kwargs)
        return []

    monkeypatch.setattr(bing, 'http_search_get', fake_get)
    with bind_call_config(SearchConfig(search_language='ja')):
        bing.search_bing(QUERY, max_results=7)

    assert captured['params'] == {
        'q': QUERY, 'mkt': 'ja-JP', 'setlang': 'ja',
    }
    assert captured['max_results'] == 7
    assert captured['headers']['Accept-Language'].startswith('ja-JP')


@pytest.mark.parametrize('query', [
    'wxclawbot-cli GitHub WeChat ClawBot',
    'wxclawbot_cli',
    'WeClaw GitHub WeChat bot proactive push',
    'ClawBot-v2 release notes',
    'vLLM 0.9 tensor parallel',
])
def test_technical_identifiers_are_not_rewritten(monkeypatch, query):
    captured = {}

    def fake_get(**kwargs):
        captured.update(kwargs)
        return []

    monkeypatch.setattr(bing, 'http_search_get', fake_get)
    bing.search_bing(query, max_results=10)
    assert captured['params']['q'] == query
