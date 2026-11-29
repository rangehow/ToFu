"""Default recovery waves must not bypass the first-wave SERP admission gate."""
from types import SimpleNamespace

import pytest

from tofu_search import SearchConfig, perform_web_search
from tofu_search.search import orchestrator

pytestmark = pytest.mark.unit
QUERY = 'quasarbot-cli GitHub QuasarBot integration'
JUNK = [
    {'url': 'https://travel.example/fukuoka', 'title': '福冈市旅游指南',
     'snippet': '福冈交通、景点与美食推荐', 'source': 'fixture'},
    {'url': 'https://travel.example/fukuoka-2', 'title': '日本福冈旅游攻略',
     'snippet': '太宰府、天神、博多运河城', 'source': 'fixture'},
]
MATCH = {'url': 'https://code.example/quasarbot-cli',
         'title': 'quasarbot-cli GitHub QuasarBot integration',
         'snippet': 'quasarbot-cli integration documentation', 'source': 'fixture'}


@pytest.fixture
def recovery(monkeypatch):
    real_time = orchestrator.time
    monkeypatch.setattr(orchestrator, 'time', SimpleNamespace(
        monotonic=real_time.monotonic, sleep=lambda _: None))
    for name in ('search_ddg_html', 'search_brave', 'search_bing',
                 'search_ddg_api', 'search_searxng', 'search_marginalia',
                 'search_via_browser'):
        monkeypatch.setattr(orchestrator, name, lambda *args, **kwargs: [])
    monkeypatch.setattr(orchestrator, 'xhs_search_available', lambda: False)
    fetched = []
    def fetch(url, **kwargs):
        fetched.append(url)
        return ('福冈的旅游交通、天气、美食和住宿详细介绍。' * 30
                if 'travel.example' in url else 'quasarbot-cli integration documentation ' * 30)
    monkeypatch.setattr(orchestrator, 'fetch_page_content', fetch)

    def run(source, rows):
        if source == 'Browser':
            monkeypatch.setattr(orchestrator, 'search_via_browser',
                                lambda *args, **kwargs: [dict(row) for row in rows])
        else:
            name = 'search_ddg_html' if source == 'DDG-HTML' else 'search_brave'
            calls = []
            def engine(*args, **kwargs):
                calls.append(1)
                return [] if len(calls) == 1 else [dict(row) for row in rows]
            monkeypatch.setattr(orchestrator, name, engine)
        results = perform_web_search(
            QUERY, fetch_pages=True, filter_pages=False, rerank=False, deepen=False,
            config=SearchConfig(search_deadline_secs=45))
        return results, fetched
    return run


@pytest.mark.parametrize('source', ['DDG-HTML', 'Brave', 'Browser'])
def test_unrelated_recovery_serp_is_rejected_before_fetch(recovery, source):
    result, fetched = recovery(source, JUNK)
    assert not result
    assert not fetched
    assert result._search_diag['unrelated_serps'][source]['reason'] == 'unrelated_serp'
    assert result._search_diag['reason'] == 'unrelated_serp'
    assert source in result._search_diag['fallback_attempts']


@pytest.mark.parametrize('source', ['DDG-HTML', 'Brave', 'Browser'])
def test_mixed_recovery_serp_keeps_a_real_identifier_match(recovery, source):
    result, fetched = recovery(source, JUNK + [MATCH])
    assert MATCH['url'] in {row['url'] for row in result}
    assert MATCH['url'] in fetched
    assert source not in result._search_diag['unrelated_serps']
