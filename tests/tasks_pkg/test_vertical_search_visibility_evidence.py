"""Offline synthetic evidence at the real chat/Paper search adapter boundaries.

The counts are fixture inputs, not production ceilings or expected UI policy.
The provider seam is synthetic and never makes a network request.
"""
from __future__ import annotations

from contextlib import nullcontext
import json
import threading
from types import SimpleNamespace

import pytest

from lib.paper import tools as paper_tools
from lib.tasks_pkg.handlers.search import _display, _handlers
from lib.tools.result_value import capture_result

pytestmark = pytest.mark.unit


def _synthetic_corpus():
    sizes = [13] + [8] * 52 + [7] * 12
    assert len(sizes) == 65 and sum(sizes) == 513
    records = []
    serial = 0
    for occurrence, size in enumerate(sizes):
        items = []
        for _ in range(size):
            index = serial
            serial += 1
            if index == 0:
                items.append(None)
            elif index == 1:
                items.append({})
            else:
                # The second occurrence reports the same URL from another
                # source; it is still an input occurrence, not a new fact.
                url_id = 2 if index == 13 else index
                items.append({'title': f'item-{index:04d}',
                              'url': f'https://example.invalid/item/{url_id}',
                              'source': f'source-{occurrence % 3}'})
        records.append({
            'domain': 'academic',
            'sources': [{'type': f'type-{occurrence % 3}',
                         'source': f'source-{occurrence % 3}',
                         'identifier': f'query-{occurrence}'}],
            'items': items,
            'content': '\n'.join(item.get('title', '') for item in items
                                 if isinstance(item, dict)),
        })
    engines = {
        f'engine-{i:02d}': [
            {'url': f'https://example.invalid/engine/{i}/{j}',
             'title': f'engine-{i:02d}-url-{j}'}
            for j in range(16 if i == 0 else (16 if i < 32 else 1))
        ] for i in range(33)
    }
    assert sum(map(len, engines.values())) == 513
    return records, engines


def _search_backend(records, engines):
    def search(query, _question, _freshness, vertical='auto'):
        index = int(query.removeprefix('query-'))
        return ([{'title': f'web-{index}',
                  'url': f'https://example.invalid/web/{index}',
                  'source': 'fixture'}], None, engines, records[index])

    def formatter(results, **_kwargs):
        return '\n'.join(row['title'] for row in results)

    return search, formatter


def _metrics(records):
    return {'records': len(records),
            'items': sum(len(record['items']) for record in records),
            'sources': sum(len(record['sources']) for record in records)}


def test_chat_and_paper_boundary_counts_with_synthetic_providers(monkeypatch):
    records, engines = _synthetic_corpus()
    search, formatter = _search_backend(records, engines)
    monkeypatch.setattr(_handlers, '_load_search_backend',
                        lambda: (SimpleNamespace(_web_search_one=search), formatter))
    # Search owns no external resources in this fixture; neither browser nor
    # site-doctor observation is connected to a real user or service.
    import lib.search.search_bridge as bridge
    import lib.site_doctor.ownership as ownership
    monkeypatch.setattr(bridge, 'bind_search_browser', lambda **_: nullcontext(None))
    monkeypatch.setattr(ownership, 'search_knowledge_scope',
                        lambda *_, **__: nullcontext(None))
    events = []
    monkeypatch.setattr(_handlers, 'append_event', lambda _task, event: events.append(event))
    queries = [{'query': f'query-{i}'} for i in range(len(records))]
    task = {'id': 'vertical-synthetic', 'aborted': False, 'lastUserQuery': ''}
    row = {'roundNum': 1, 'toolCallId': 'fixture', 'toolName': 'web_search'}
    _, chat_text, _ = _handlers._handle_web_search(
        task, {}, 'web_search', 'fixture', {'queries': queries}, 1, row, {}, '', False)
    chat_event = next(event for event in reversed(events) if event['type'] == 'tool_result')
    canonical = json.loads(capture_result(chat_text).text())['observations']
    chat_canonical = [entry['vertical'] for entry in canonical]
    assert _metrics(row['verticals']) == _metrics(chat_event['verticals']) == _metrics(records)
    assert _metrics(chat_canonical) == _metrics(records)
    assert row['verticals'][0]['items'][0] is None
    assert row['verticals'][0]['items'][1] == {}
    assert row['verticals'][0]['items'][2]['url'] == row['verticals'][1]['items'][0]['url']

    backend = paper_tools.PaperSearchBackend(
        web_search_one=search, fetch_url_one=lambda *a, **k: None,
        format_search_response=formatter,
        format_search_display=_display._format_search_display_for_results,
        format_fetch_display=_display._format_fetch_display,
        vertical_header_for_llm=_display._vertical_header_for_llm,
        vertical_to_sse_payload=_display._vertical_to_sse_payload,
    )
    monkeypatch.setattr(paper_tools, 'load_paper_search_backend', lambda: backend)
    paper_task = {'round_counter': 0, 'tool_rounds': []}
    messages, paper_events = [], []
    execute = paper_tools.make_paper_task_tool_executor(
        paper_task, messages, user_question='', abort_signal=threading.Event(),
        exec_shim={}, result_budget=paper_tools.PaperToolResultBudgetV2(),
        paper_tool_executor=paper_tools.execute_paper_tool,
        on_tool_event=paper_events.append, log_prefix='[Synthetic]')
    execute(0, {'id': 'fixture', 'function': {
        'name': 'web_search', 'arguments': json.dumps({'queries': queries})}})
    paper_row = paper_task['tool_rounds'][0]
    paper_event = next(event for event in reversed(paper_events) if event['type'] == 'tool_done')
    assert _metrics(paper_row['verticals']) == _metrics(paper_event['verticals']) == _metrics(records)

    # Single-query engine diagnostics are transported; batch diagnostics are
    # observed separately rather than pinned as a permanent product behavior.
    events.clear()
    one_row = {'roundNum': 2, 'toolCallId': 'single', 'toolName': 'web_search'}
    _, one_text, _ = _handlers._handle_web_search(
        task, {}, 'web_search', 'single', {'query': 'query-0'}, 2,
        one_row, {}, '', False)
    one_event = next(event for event in reversed(events) if event['type'] == 'tool_result')
    assert one_row['engineBreakdown'] == one_event['engineBreakdown'] == engines
    one_canonical = json.loads(capture_result(one_text).text())['observations'][0]
    assert one_canonical['engine_breakdown'] == engines

    print('SYNTHETIC_BACKEND ' + json.dumps({
        'input': _metrics(records),
        'chat_event': _metrics(chat_event['verticals']),
        'chat_canonical_pre_settlement': _metrics(chat_canonical),
        'chat_pre_budget_title_markers': str(chat_text).count('item-'),
        'chat_batch_engine_breakdown_field': 'engineBreakdown' in chat_event,
        'paper_event': _metrics(paper_event['verticals']),
        'paper_round': _metrics(paper_row['verticals']),
        'paper_event_tool_content_chars': len(paper_event.get('toolContent', '')),
        'paper_model_title_markers': str(messages[-1]['content']).count('item-'),
        'paper_batch_engine_breakdown_field': 'engineBreakdown' in paper_event,
        'single_engine_names': len(one_event['engineBreakdown']),
        'single_engine_urls': sum(map(len, one_event['engineBreakdown'].values())),
        'single_canonical_engine_urls': sum(map(len, one_canonical['engine_breakdown'].values())),
    }, sort_keys=True))
