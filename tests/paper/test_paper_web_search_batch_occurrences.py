"""Paper's model-facing search adapter preserves every batch occurrence offline."""
import json
import threading
from collections import Counter

import pytest

from lib.paper.tools import PaperSearchBackend, execute_paper_tool

pytestmark = pytest.mark.unit


def _backend(calls):
    lock = threading.Lock()

    def search(query, question, freshness, vertical='auto'):
        with lock:
            calls.append((query, freshness, vertical))
        if query == 'fail':
            raise RuntimeError('injected search failure')
        identity = f'{query}-{freshness or "default"}'
        return ([{'id': identity, 'title': f'title-{identity}',
                  'source': f'source-{identity}'}], None, None, None)

    return PaperSearchBackend(
        web_search_one=search, fetch_url_one=lambda *a, **k: None,
        format_search_response=lambda results, **kwargs: results[0]['title'],
        format_search_display=lambda results: [dict(result) for result in results],
        format_fetch_display=lambda *a, **k: {},
        vertical_header_for_llm=lambda result: '',
        vertical_to_sse_payload=lambda result: None,
    )


@pytest.mark.parametrize('count', [0, 1, 5, 6, 8])
def test_paper_search_processes_all_occurrences(count):
    calls = []
    specs = [{'query': f'paper-{i}'} for i in range(count)]
    text, display, *_ = execute_paper_tool(
        'web_search', json.dumps({'queries': specs}), search_backend=_backend(calls))
    if not count:
        assert not calls and 'Error' in text
        return
    assert Counter(q for q, _, _ in calls) == Counter(s['query'] for s in specs)
    assert [(r['_q'], r['id'], r['source']) for r in display] == [
        (s['query'], s['query'] + '-default', 'source-' + s['query'] + '-default')
        for s in specs]
    positions = [text.index('title-' + s['query'] + '-default') for s in specs]
    assert positions == sorted(positions)


def test_paper_late_failure_and_duplicate_do_not_drop_siblings():
    calls = []
    specs = [{'query': 'duplicate', 'freshness': 'day'}]
    specs += [{'query': f'other-{i}'} for i in range(4)]
    specs += [{'query': 'fail'}, {'query': 'duplicate', 'freshness': 'week'},
              {'query': 'last'}]
    text, display, *_ = execute_paper_tool(
        'web_search', json.dumps({'queries': specs}), search_backend=_backend(calls))
    assert Counter((q, f) for q, f, _ in calls) == Counter(
        (s['query'], s.get('freshness', '')) for s in specs)
    assert [r['id'] for r in display] == [
        s['query'] + '-' + s.get('freshness', 'default')
        for s in specs if s['query'] != 'fail']
    assert text.index('title-duplicate-day') < text.index('Search for "fail" failed')
    assert text.index('Search for "fail" failed') < text.index('title-duplicate-week')
    assert 'title-last-default' in text
