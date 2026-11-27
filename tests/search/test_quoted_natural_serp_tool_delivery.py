"""Unverified translated search listings survive real tool delivery and cache."""

import json
import time
from concurrent.futures import Future
from types import SimpleNamespace

import pytest

from lib.tasks_pkg.handlers.search import _handlers
from lib.tasks_pkg.streaming_tool_executor import StreamingToolAccumulator
from lib.tools.result_value import capture_result
from tofu_search import SearchConfig, perform_web_search
from tofu_search.search import orchestrator
from tofu_search.search.format import format_search_for_tool_response

pytestmark = pytest.mark.unit

QUERY = 'site:standards.example/docs "artificial intelligence" standard'
CANDIDATE = {
    'title': '人工智能标准', 'snippet': '人工智能国家标准与指南',
    'url': 'https://standards.example/docs/znrg', 'source': 'Bing',
}


@pytest.mark.parametrize('batch', [False, True])
def test_serial_streaming_and_prefetch_cache_preserve_uncertainty(monkeypatch, tmp_path, batch):
    observed_queries = []

    def bing(query, *args, **kwargs):
        observed_queries.append(query)
        return [dict(CANDIDATE)]

    monkeypatch.setattr(orchestrator, 'search_bing', bing)

    def actual_search(query, user_question, freshness, vertical='auto'):
        result = perform_web_search(
            query, engines=['Bing'], fetch_pages=False, filter_pages=False,
            rerank=False, deepen=False, config=SearchConfig(search_deadline_secs=5))
        return result, result._search_diag, result._engine_breakdown, None

    backend = SimpleNamespace(_web_search_one=actual_search)
    monkeypatch.setattr(_handlers, '_load_search_backend',
                        lambda: (backend, format_search_for_tool_response))
    monkeypatch.setattr(_handlers, 'append_event', lambda *args, **kwargs: None)
    task = {'id': 'quoted-serp', '_userId': 17, 'model': 'test-model',
            'lastUserQuery': 'standards', '_tool_result_cache': {}, 'aborted': False}
    args = {'queries': [QUERY, QUERY]} if batch else {'query': QUERY}
    round_entry = {}
    _, serial, is_search = _handlers._handle_web_search(
        task, {}, 'web_search', 'call', args, 1, round_entry, {}, str(tmp_path), False)
    stream = StreamingToolAccumulator(task, project_path=str(tmp_path))
    streamed = stream._execute_one('web_search', args)

    assert is_search and round_entry['results'] == []
    assert round_entry['_cacheableResult'] is False
    assert str(serial) == str(streamed)
    assert CANDIDATE['url'] in serial
    assert 'not evidence of relevance or absence' in serial
    if batch:
        assert f'=== Search: {QUERY} ===' in serial
    original = json.loads(capture_result(serial).text())['observations']
    assert len(original) == (2 if batch else 1)
    for item in original:
        assert item['query'] == QUERY and item['results'] == []
        assert item['diagnostics']['usable_count'] == 0
        assert item['unverified_candidates'][0]['url'] == CANDIDATE['url']
        assert item['unverified_candidates'][0]['relevance'] == 'unverified'

    future = Future()
    future.set_result(streamed)
    stream._futures = {'call': (future, 'web_search', args, time.monotonic())}
    assert stream.inject_into_cache(task) == 1
    cached = next(iter(task['_tool_result_cache'].values()))
    assert str(cached[0]) == str(streamed)
    assert 'not evidence of relevance or absence' in cached[0]
    assert json.loads(capture_result(cached[0]).text())['observations'] == original
    assert all(query == QUERY for query in observed_queries)
