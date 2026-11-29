"""Already received body evidence survives web-search delivery without new fetches."""

import json
import time
from concurrent.futures import Future
from types import SimpleNamespace

import pytest

from lib.tasks_pkg.handlers.search import _handlers
from lib.tasks_pkg.streaming_tool_executor import StreamingToolAccumulator
from lib.tools.result_value import capture_result
from tofu_search import SearchConfig, perform_web_search
from tofu_search.config import get_config
from tofu_search.search import orchestrator
from tofu_search.search.format import format_search_for_tool_response

pytestmark = pytest.mark.unit

QUERY = '"S5M2" firmware'
URL = 'https://guide.example/firmware-manual'
BODY = 'S5M2 firmware installation and instructions. ' * 10


@pytest.mark.parametrize('batch', [False, True])
def test_received_body_and_provenance_survive_single_batch_stream_and_prefetch(
        monkeypatch, tmp_path, batch):
    backend_calls = []
    engine_calls = []
    fetch_attempts = []
    request_attempts = []

    def forbidden_fetch(url, **kwargs):
        fetch_attempts.append(url)
        raise AssertionError('A provider body must not enter the fetch path')

    monkeypatch.setattr(orchestrator, 'fetch_page_content', forbidden_fetch)

    def forbidden_request(_adapter, _wire, request, **kwargs):
        request_attempts.append(request.url)
        raise AssertionError('A provider body must not cause another HTTP request')

    def bing(query, n, freshness):
        engine_calls.append((query, freshness, get_config().search_language))
        return [{'url': URL, 'title': '相机固件安装指南', 'snippet': '安装说明',
                 'full_content': BODY, 'source': 'Bing'}]

    monkeypatch.setattr(orchestrator, 'search_bing', bing)

    def actual_search(query, user_question, freshness, vertical='auto', ui_language=''):
        backend_calls.append((query, user_question, freshness, vertical, ui_language))
        config = SearchConfig(search_deadline_secs=5, search_language=ui_language,
                              requests_transport=forbidden_request, proxy_url='',
                              proxy_dual_attempt=False)
        result = perform_web_search(query, engines=['Bing'], freshness=freshness,
            fetch_pages=True, filter_pages=False, rerank=False, deepen=False, config=config)
        return result, result._search_diag, result._engine_breakdown, None

    monkeypatch.setattr(_handlers, '_load_search_backend',
        lambda: (SimpleNamespace(_web_search_one=actual_search), format_search_for_tool_response))
    monkeypatch.setattr(_handlers, 'append_event', lambda *args, **kwargs: None)
    cfg = {'uiLang': 'ja'}
    task = {'id': 'existing-body', '_userId': 17, 'model': 'test-model', 'config': cfg,
            'lastUserQuery': 'camera question', '_tool_result_cache': {}, 'aborted': False}
    args = ({'queries': [QUERY, QUERY], 'freshness': 'week', 'vertical': 'off'}
            if batch else {'query': QUERY, 'freshness': 'week', 'vertical': 'off'})
    round_entry = {}
    _, serial, is_search = _handlers._handle_web_search(
        task, {}, 'web_search', 'call', args, 1, round_entry, cfg, str(tmp_path), False)
    stream = StreamingToolAccumulator(task, project_path=str(tmp_path))
    streamed = stream._execute_one('web_search', args)

    expected_observations = 2 if batch else 1
    assert is_search and len(round_entry['results']) == expected_observations
    assert str(serial) == str(streamed)
    assert URL in serial and 'S5M2 firmware' in serial
    assert not fetch_attempts and not request_attempts
    assert len(backend_calls) == len(engine_calls) == 2 * expected_observations
    assert all(call == (QUERY, 'camera question', 'week', 'off', 'ja') for call in backend_calls)
    assert all(call == (QUERY, 'week', 'ja') for call in engine_calls)

    original = json.loads(capture_result(serial).text())['observations']
    assert len(original) == expected_observations
    for observation in original:
        assert observation['query'] == QUERY
        source = observation['results'][0]
        assert source['url'] == URL and source['full_content'] == BODY
        assert source['sources'] == ['Bing'] and source['relevance'] == 'lexical_match'
        assert source['relevance_evidence']['sources']['body']['status'] == 'lexical_match'

    future = Future()
    future.set_result(streamed)
    stream._futures = {'call': (future, 'web_search', args, time.monotonic())}
    assert stream.inject_into_cache(task) == 1
    cached = next(iter(task['_tool_result_cache'].values()))
    assert str(cached[0]) == str(serial)
    assert json.loads(capture_result(cached[0]).text())['observations'] == original
    assert not fetch_attempts and not request_attempts
