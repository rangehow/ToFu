"""An engine's unrelated locale/trending SERP must not become delivered results."""

import pytest

from tofu_search.search import orchestrator
from tofu_search.search.quality import (
    annotate_relevance,
    query_identifiers,
    unrelated_serp_evidence,
)

pytestmark = pytest.mark.unit

QUERY = 'wxclawbot-cli GitHub WeChat ClawBot'
FUKUOKA = [
    {'url': 'https://travel.example/fukuoka', 'title': '福冈市旅游指南',
     'snippet': '福冈的交通、景点与美食推荐', 'source': 'Bing'},
    {'url': 'https://travel.example/fukuoka-2', 'title': '日本福冈旅游攻略',
     'snippet': '太宰府、天神、博多运河城', 'source': 'Bing'},
]
RELEVANT = [
    {'url': 'https://github.com/topics/wechat-clawbot',
     'title': 'wechat-clawbot · GitHub Topics · GitHub',
     'snippet': 'WeChat ClawBot plugins and setup.', 'source': 'DDG-HTML'},
    {'url': 'https://v2ex.com/t/1',
     'title': '开源 WeClaw，让微信 ClawBot 接入任意 Agent - V2EX',
     'snippet': 'WeClaw lets WeChat ClawBot connect to any agent.',
     'source': 'DDG-HTML'},
]


def test_identifiers_cover_hyphen_and_camel_case_technical_names():
    assert query_identifiers(QUERY) == ['wxclawbot-cli', 'WeChat', 'ClawBot']
    assert query_identifiers('WeClaw GitHub WeChat bot proactive push') == [
        'WeClaw', 'WeChat']


def test_whole_serp_without_any_identifier_is_unrelated():
    evidence = unrelated_serp_evidence(QUERY, FUKUOKA)
    assert evidence['reason'] == 'unrelated_serp'
    assert evidence['result_count'] == 2
    assert evidence['identifiers'] == ['wxclawbot-cli', 'WeChat', 'ClawBot']


def test_one_identifier_in_the_serp_is_enough_to_keep_the_batch():
    assert unrelated_serp_evidence(QUERY, RELEVANT) is None


def test_provider_crawled_body_identifier_keeps_the_batch():
    row = dict(RELEVANT[0], title='Alpha', snippet='',
               full_content='wxclawbot-cli README and setup.')
    assert unrelated_serp_evidence(QUERY, [row]) is None


def test_a_query_without_a_distinctive_identifier_is_never_batch_rejected():
    assert unrelated_serp_evidence('best pizza', FUKUOKA) is None


@pytest.mark.parametrize('query,row', [
    # Ordinary subject words and their translations are not identifiers; a
    # lexical miss cannot justify rejecting a complete language-specific SERP.
    ('satellite calibration instructions',
     {'url': 'https://observatory.example/manual', 'title': '衛星の較正方法',
      'snippet': '観測機器の手順を説明します。'}),
    ('天文望远镜 校准指南',
     {'url': 'https://observatory.example/manual', 'title': 'Telescope alignment guide',
      'snippet': 'A guide to aligning an astronomical instrument.'}),
    # A recognizable technical subject in the original URL/body is evidence
    # the provider did search it, even if the listing itself is translated.
    ('Alpha-123 official documentation',
     {'url': 'https://docs.example/alpha-123', 'title': '产品使用指南',
      'snippet': '安装和设置说明。'}),
    ('Alpha-123 official documentation',
     {'url': 'https://docs.example/manual', 'title': 'Guía de instalación',
      'snippet': 'Configuración y uso.', 'full_content': 'Alpha-123 setup instructions.'}),
])
def test_international_or_alternate_wording_is_not_batch_rejected(query, row):
    assert unrelated_serp_evidence(query, [row]) is None


def test_prose_match_cannot_upgrade_an_unrelated_row():
    row = {'url': 'https://travel.example/fukuoka', 'title': '福冈市旅游指南',
           'snippet': '福冈的交通、景点与美食推荐'}
    assert annotate_relevance(row, QUERY)['relevance'] == 'unverified'


def test_unrelated_bing_batch_is_rejected_and_ddg_fallback_is_delivered(monkeypatch):
    monkeypatch.setattr(orchestrator, 'search_bing',
                        lambda *args, **kwargs: [dict(row) for row in FUKUOKA])
    monkeypatch.setattr(orchestrator, 'search_ddg_html',
                        lambda *args, **kwargs: [dict(row) for row in RELEVANT])
    for name in ('search_brave', 'search_ddg_api', 'search_searxng',
                 'search_marginalia', 'search_via_browser'):
        monkeypatch.setattr(orchestrator, name, lambda *args, **kwargs: [])

    results = orchestrator.perform_web_search(
        QUERY, engines=['Bing', 'DDG-HTML'], fetch_pages=False,
        filter_pages=False, rerank=False)

    assert [row['url'] for row in results] == [row['url'] for row in RELEVANT]
    unrelated = results._search_diag['unrelated_serps']
    assert set(unrelated) == {'Bing'}
    assert unrelated['Bing']['identifiers'] == [
        'wxclawbot-cli', 'WeChat', 'ClawBot']
    assert all('福冈' not in row['title'] for row in results)
    # Each delivered row explains its provider, exact query and lexical verdict.
    for row in results:
        assert row['relevance_evidence']['provider'] == 'DDG-HTML'
        assert row['relevance_evidence']['query'] == QUERY
        assert row['relevance'] in ('lexical_match', 'weak_match')


def test_unrelated_empty_failed_and_unavailable_sources_remain_distinct(monkeypatch):
    from tofu_search.search._common import EngineUnavailable
    from tofu_search.search.format import format_search_for_tool_response

    monkeypatch.setattr(orchestrator, 'search_bing', lambda *args: FUKUOKA)
    monkeypatch.setattr(orchestrator, 'search_ddg_api', lambda *args: [])
    monkeypatch.setattr(orchestrator, 'search_brave',
                        lambda *args: EngineUnavailable('circuit_open'))
    monkeypatch.setattr(orchestrator, 'search_searxng',
                        lambda *args: EngineUnavailable('circuit_open'))

    def failed(*args):
        raise OSError('injected search transport failure')

    monkeypatch.setattr(orchestrator, 'search_ddg_html', failed)
    result = orchestrator.perform_web_search(
        QUERY, engines=['Bing', 'DDG-API', 'Brave', 'SearXNG', 'DDG-HTML'],
        fetch_pages=False, filter_pages=False, rerank=False, deepen=False)
    assert not result
    diag = result._search_diag
    assert diag['reason'] == 'unrelated_serp'
    assert set(diag['unrelated_serps']) == {'Bing'}
    assert diag['engine_empty'] == ['DDG-API']
    assert set(diag['engine_errors']) == {'DDG-HTML'}
    assert diag['engine_unavailable'] == {'Brave': 'circuit_open', 'SearXNG': 'circuit_open'}
    rendered = format_search_for_tool_response(result)
    assert 'failed=DDG-HTML' in rendered
    assert 'unavailable=Brave,SearXNG' in rendered
    assert 'empty=DDG-API' in rendered
    assert 'does not prove absence' in rendered


def test_only_unrelated_sources_returns_no_noise_with_a_diagnosis(monkeypatch):
    monkeypatch.setattr(orchestrator, 'search_bing',
                        lambda *args, **kwargs: [dict(row) for row in FUKUOKA])
    for name in ('search_ddg_html', 'search_brave', 'search_ddg_api',
                 'search_searxng', 'search_marginalia', 'search_via_browser'):
        monkeypatch.setattr(orchestrator, name, lambda *args, **kwargs: [])

    results = orchestrator.perform_web_search(
        QUERY, engines=['Bing'], fetch_pages=False,
        filter_pages=False, rerank=False)

    assert list(results) == []
    diag = results._search_diag
    assert diag['reason'] == 'unrelated_serp'
    assert 'unrelated locale/trending results' in diag['reason_detail']
    assert diag['unrelated_serps']['Bing']['titles'] == [
        '福冈市旅游指南', '日本福冈旅游攻略']
