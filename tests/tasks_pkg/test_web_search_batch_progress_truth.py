"""Truthful search progress at the real parser/handler/dispatch boundary.

Only the provider and event transport in the independent audit fixture are
synthetic. Existing event fields carry call identity, count, result and detail;
no real provider, network, model or browser is used.
"""
from __future__ import annotations

import json
import re
import threading

import pytest

from lib.agent_core.events import validate_event
from lib.tools.search import WEB_SEARCH_MAX_QUERY_CHARS
from tests.tasks_pkg.test_web_search_pipeline_audit_fixture import (
    invoke, make_task, rig as rig,
)

pytestmark = pytest.mark.unit


def _progress(events):
    return [event for event in events
            if event.get('type') == 'tool_progress' and 'batchOk' in event]


def _assert_events(events, expected, *, call_id='search-0'):
    """Expected entries are (original query, outcome, diagnostic code)."""
    progress = _progress(events)
    assert len(progress) == len(expected), progress
    assert [event['batchDone'] for event in progress] == list(range(1, len(expected) + 1))
    assert all(event['batchTotal'] == len(expected) for event in progress)
    assert all(event['toolCallId'] == call_id for event in progress)
    assert all(not validate_event(event) for event in progress)
    by_position = {}
    for event in progress:
        match = re.search(r'\[item (\d+)\]', event['detail'])
        assert match, event
        position = int(match.group(1)) - 1
        assert position not in by_position, progress
        by_position[position] = event
    assert set(by_position) == set(range(len(expected)))
    for position, (query, ok, reason) in enumerate(expected):
        event = by_position[position]
        assert event['batchItem'] == query
        assert event['batchOk'] is ok
        if reason:
            assert reason in event['detail']
    return progress


def test_mixed_refusal_and_network_failure_have_one_truthful_raw_frame_each(rig):
    fake, events = rig
    fake.phase = 'partial'
    long_query = 'x' * (WEB_SEARCH_MAX_QUERY_CHARS + 1)
    specs = [{'query': query, 'vertical': 'off'} for query in ('alpha', 'beta', long_query)]
    row, content, _ = invoke(make_task(), {'queries': specs}, number=0, streaming=False)
    print('RAW_PROGRESS ' + json.dumps(_progress(events), ensure_ascii=False, sort_keys=True))
    assert len(fake.calls) == 2
    assert len(row['results']) == 1 and 'at most 400' in content
    progress = _assert_events(events, [('alpha', True, None), ('beta', False, 'network_error'),
                                       (long_query, False, 'query_too_long')])
    assert all('synthetic outage' not in event['detail'] for event in progress)
    assert 'beta' in content and 'network' in content.lower()


@pytest.mark.parametrize('count', [0, 1, 5, 8])
def test_input_cardinality_and_original_positions(rig, count):
    fake, events = rig
    specs = [{'query': f'query-{index}', 'vertical': 'off'} for index in range(count)]
    row, content, _ = invoke(make_task(), {'queries': specs}, number=0, streaming=False)
    if not count:
        assert not _progress(events) and not fake.calls
        assert 'error' in str(content).lower()
        return
    assert len(fake.calls) == count and len(row['results']) == count
    _assert_events(events, [(spec['query'], True, None) for spec in specs])


def test_duplicates_and_empty_input_are_distinct_original_occurrences(rig):
    fake, events = rig
    specs = [{'query': 'duplicate', 'vertical': 'off'}, {'query': '', 'vertical': 'off'},
             {'query': 'duplicate', 'vertical': 'off'}]
    row, content, _ = invoke(make_task(), {'queries': specs}, number=0, streaming=False)
    assert [call[1] for call in fake.calls].count('duplicate') == 2
    assert len(row['results']) == 2
    _assert_events(events, [('duplicate', True, None), ('', False, 'empty_query'),
                            ('duplicate', True, None)])
    assert 'non-empty' in str(content).lower()


def test_all_empty_and_all_clean_no_matches_are_not_conflated(rig):
    fake, events = rig
    blanks = [{'query': ''}, {'query': '   '}]
    row, content, _ = invoke(make_task(), {'queries': blanks}, number=0, streaming=False)
    assert not fake.calls and all(result.get('type') == 'error' for result in row['results'])
    _assert_events(events, [('', False, 'empty_query'), ('   ', False, 'empty_query')])
    assert 'error' in str(content).lower()

    events.clear()
    fake.phase = 'empty'
    _, content, _ = invoke(make_task(conversation='empty-result'), {'queries': [
        {'query': 'first', 'vertical': 'off'}, {'query': 'second', 'vertical': 'off'}]},
        number=0, streaming=False)
    _assert_events(events, [('first', True, 'no_matches'), ('second', True, 'no_matches')])
    assert 'no match' in str(content).lower() or 'no result' in str(content).lower()


def test_reverse_completion_keeps_live_event_and_original_index(rig, monkeypatch):
    from lib.tasks_pkg.handlers.search import _core
    fake, events = rig
    first_waiting, last_done = threading.Event(), threading.Event()
    original = _core.perform_web_search

    def search(query, **kwargs):
        if query == 'first':
            first_waiting.set()
            assert last_done.wait(10)
        else:
            assert first_waiting.wait(10)
        result = original(query, **kwargs)
        if query == 'last':
            last_done.set()
        return result

    monkeypatch.setattr(_core, 'perform_web_search', search)
    _, content, _ = invoke(make_task(), {'queries': [
        {'query': 'first', 'vertical': 'off'}, {'query': 'last', 'vertical': 'off'}]},
        number=0, streaming=False)
    progress = _assert_events(events, [('first', True, None), ('last', True, None)])
    assert [event['batchItem'] for event in progress] == ['last', 'first']
    assert str(content).index('first') < str(content).index('last')


def test_schema_invalid_item_is_rejected_before_the_handler(rig):
    fake, events = rig
    row, content, _ = invoke(make_task(), {'queries': [
        {'query': None}, {'query': 'otherwise-valid'}]}, number=0, streaming=False)
    assert not fake.calls and not _progress(events)
    assert row['status'] == 'rejected'
    assert 'query' in str(content).lower()


def test_reporter_serializes_concurrent_receipts_and_sanitizes_reason(monkeypatch):
    from concurrent.futures import ThreadPoolExecutor
    from lib.tasks_pkg.handlers.search import _handlers

    events = []
    monkeypatch.setattr(_handlers, 'append_event', lambda _task, event: events.append(event))
    report = _handlers._search_batch_progress_reporter(
        {}, 9, {'toolCallId': 'parallel-id', 'toolName': 'web_search'}, 8)
    barrier = threading.Barrier(8)

    def settle(index):
        barrier.wait(timeout=10)
        reason = 'fixture-private-value' if index == 2 else 'network_error'
        report(index, f'query-{index}', True, diagnostic={'reason': reason,
               'reason_detail': 'fixture-private-value'})

    with ThreadPoolExecutor(max_workers=8) as pool:
        list(pool.map(settle, range(8)))
    expected = [(f'query-{index}', False,
                 'search_failed' if index == 2 else 'network_error') for index in range(8)]
    progress = _assert_events(events, expected, call_id='parallel-id')
    assert all('fixture-private-value' not in event['detail'] for event in progress)


def test_stop_during_batch_marks_unstarted_occurrences_failed(rig, monkeypatch):
    from lib.observability import InstrumentedThreadPoolExecutor
    from lib.tasks_pkg.handlers.search import _core

    fake, events = rig
    task = make_task()
    original_search = _core.perform_web_search
    original_submit = InstrumentedThreadPoolExecutor.submit
    first_finished = threading.Event()
    submissions = 0

    def observed(query, **kwargs):
        result = original_search(query, **kwargs)
        first_finished.set()
        return result

    def submit(pool, fn, *args, **kwargs):
        nonlocal submissions
        if pool.metric_pool == 'tool-handler-batch':
            submissions += 1
            if submissions == 3:
                assert first_finished.wait(10)
                task['aborted'] = True
                task['_abort_reason'] = 'user_abort'
        return original_submit(pool, fn, *args, **kwargs)

    monkeypatch.setattr(_core, 'perform_web_search', observed)
    monkeypatch.setattr(InstrumentedThreadPoolExecutor, 'submit', submit)
    args = {'queries': [{'query': f'cancel-{index}', 'vertical': 'off'}
                        for index in range(8)]}
    _row, content, _ = invoke(task, args, number=0, streaming=False)
    progress = _progress(events)
    assert 1 <= len(fake.calls) <= 2
    assert all(call[1] in {'cancel-0', 'cancel-1'} for call in fake.calls)
    assert 'cancel' in str(content).lower() or 'abort' in str(content).lower()
    assert len(progress) == 8 and all(event['batchTotal'] == 8 for event in progress)
    assert [event['batchDone'] for event in progress] == list(range(1, 9))
    for event in progress:
        if event['batchItem'] in {f'cancel-{index}' for index in range(2, 8)}:
            assert event['batchOk'] is False and 'cancelled' in event['detail']


def test_streaming_still_preserves_failure_and_source_evidence(rig):
    """Streaming's own progress reporter is a separate in-flight owner."""
    fake, _events = rig
    fake.phase = 'partial'
    long_query = 'x' * (WEB_SEARCH_MAX_QUERY_CHARS + 1)
    row, content, _ = invoke(make_task(), {'queries': [
        {'query': query, 'vertical': 'off'} for query in ('alpha', 'beta', long_query)]},
        number=0, streaming=True)
    assert len(fake.calls) == 2
    assert row['results'][0]['_q'] == 'alpha'
    assert 'at most 400' in str(content) and 'beta' in str(content)


def test_clean_empty_and_partial_engine_failure_have_different_progress(monkeypatch):
    from lib.tasks_pkg.handlers.search import _handlers

    events = []
    monkeypatch.setattr(_handlers, 'append_event', lambda _task, event: events.append(event))
    report = _handlers._search_batch_progress_reporter(
        {}, 0, {'toolCallId': 'parallel-id', 'toolName': 'web_search'}, 2)
    report(0, 'clean-empty', True,
           diagnostic={'reason': 'no_matches', 'engine_errors': {}})
    report(1, 'partial-empty', True,
           diagnostic={'reason': 'no_matches', 'engine_errors': {'engine': 'private-error'}})
    _assert_events(events, [('clean-empty', True, 'no_matches'),
                            ('partial-empty', False, 'partial_network_error')],
                   call_id='parallel-id')
    assert all('private-error' not in event['detail'] for event in events)


def test_progress_keeps_original_query_label_when_search_trims_it(rig):
    fake, events = rig
    _, content, _ = invoke(make_task(), {'queries': [
        {'query': '  alpha  ', 'vertical': 'off'}]}, number=0, streaming=False)
    assert [call[1] for call in fake.calls] == ['alpha']
    _assert_events(events, [('  alpha  ', True, None)])
    assert 'alpha' in str(content)


def test_exception_is_a_safe_failure_not_a_worker_success(rig):
    fake, events = rig
    fake.phase = 'raise'
    invoke(make_task(), {'queries': [
        {'query': 'broken', 'vertical': 'off'}]}, number=0, streaming=False)
    progress = _assert_events(events, [('broken', False, 'search_failed')])
    assert 'synthetic engine unavailable' not in progress[0]['detail']
