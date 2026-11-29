"""Offline model-entry coverage for batch web_search occurrence fidelity.

The search backend is the only substituted execution dependency. Streaming
uses the real callback, prefetch cache and parser; both lanes settle through
execute_tool_pipeline. No network or model provider is contacted.
"""
from __future__ import annotations

from collections import Counter
from concurrent.futures import ThreadPoolExecutor
import importlib
import json
import threading
from types import SimpleNamespace

import pytest

from lib.tasks_pkg.streaming_tool_executor import StreamingToolAccumulator
from lib.tasks_pkg.tool_dispatch.api import execute_tool_pipeline, parse_tool_calls
from lib.tools.contracts import adapt_legacy_tool_contract
from lib.tools.search import build_search_tool

pytestmark = pytest.mark.unit
pytest_plugins = ['tests._artifact_sidecar']


def _task(owner=41, language=''):
    schema = build_search_tool()
    return {
        'id': f'batch-model-entry-{owner}', 'convId': f'batch-chat-{owner}',
        '_userId': owner, 'model': 'fixture-model', 'status': 'running',
        'aborted': False, 'lastUserQuery': f'owner-question-{owner}',
        '_invocationStorageFree': True,
        'config': {'autoApply': True, **({'uiLang': language} if language else {})},
        '_tool_schema': [schema],
        '_executable_tool_catalog': [schema],
        '_toolContractDocumentsByName': {
            'web_search': adapt_legacy_tool_contract(schema).search_document()},
        '_tool_result_cache': {}, 'toolRounds': [], 'events': [],
        'events_lock': threading.Lock(),
    }


@pytest.fixture(autouse=True)
def isolated_event_sink(monkeypatch):
    """Do not register synthetic tasks in the process-global live runtime."""
    from lib.tasks_pkg import streaming_tool_executor
    from lib.tasks_pkg.executor import _finalize
    from lib.tasks_pkg.handlers.search import _handlers
    from lib.tasks_pkg.tool_dispatch import _heartbeat, _parse, _pipeline

    lock = threading.Lock()

    def record(task, event):
        with lock:
            task['events'].append(dict(event))

    for module in (streaming_tool_executor, _finalize, _handlers,
                   _heartbeat, _parse, _pipeline):
        monkeypatch.setattr(module, 'append_event', record, raising=False)


@pytest.fixture
def offline_backend(monkeypatch):
    from lib.tasks_pkg.handlers.search import _handlers
    from lib.search.browser_scope import current_browser_identity

    calls = []
    lock = threading.Lock()

    def search(query, user_question, freshness, vertical='auto', **kwargs):
        binding = current_browser_identity()
        with lock:
            calls.append((query, user_question, freshness, vertical, binding.user_id,
                          kwargs.get('ui_language', '')))
        if query == 'failing-query':
            raise RuntimeError('injected search failure')
        identity = f'{query}-{freshness or "default"}'
        return ([{'id': identity, 'title': f'title-{identity}',
                  'url': f'https://example.invalid/{identity}',
                  'snippet': f'body-{identity} {user_question} {kwargs.get("ui_language", "")}',
                  'source': f'source-{identity}', 'owner': user_question}],
                None, None, None)

    formatter = importlib.import_module('tofu_search.search').format_search_for_tool_response
    monkeypatch.setattr(_handlers, '_load_search_backend', lambda: (
        SimpleNamespace(_web_search_one=search), formatter))
    return calls


def _run(task, args, lane):
    call = {'id': f'call-{task["_userId"]}', 'type': 'function', 'function': {
        'name': 'web_search', 'arguments': json.dumps(args)}}
    assistant = {'role': 'assistant', 'content': '', 'tool_calls': [call]}
    accumulator = StreamingToolAccumulator(task, None, round_num=1)
    try:
        if lane == 'stream':
            accumulator.on_tool_call_ready(call)
            accumulator.reconcile_announced_rounds(assistant)
            injected = accumulator.inject_into_cache(task)
        else:
            injected = 0
        parsed, _ = parse_tool_calls(
            assistant, task, round_num=1, tool_round_num=accumulator.tool_round_num,
            project_enabled=False, early_announced=accumulator.announced_tc_map)
        assert len(parsed) == 1
        messages = [assistant]
        execute_tool_pipeline(task, parsed, cfg=task['config'], project_path=None,
            project_enabled=False, tool_list=[build_search_tool()], messages=messages,
            all_search_results_text=[], round_num=1, model='fixture-model')
        assert len(messages) == 2 and messages[1]['role'] == 'tool'
        assert messages[1]['tool_call_id'] == call['id']
        return parsed[0][5], messages[1]['content'], injected
    finally:
        accumulator.close(wait=True)


@pytest.mark.parametrize('lane', ['serial', 'stream'])
@pytest.mark.parametrize('count', [0, 1, 5, 6, 8])
def test_model_entry_processes_every_declared_occurrence(offline_backend, lane, count):
    schema = build_search_tool()['function']['parameters']['properties']['queries']
    assert schema['type'] == 'array' and 'maxItems' not in schema
    assert schema['items']['type'] == 'object'
    specs = [{'query': f'item-{i}', 'freshness': 'day', 'vertical': 'off'}
             for i in range(count)]
    row, content, injected = _run(_task(), {'queries': specs}, lane)
    if count == 0:
        assert not offline_backend
        assert 'Error' in str(content) or 'error' in str(content).lower()
        return
    assert Counter(call[0] for call in offline_backend) == Counter(s['query'] for s in specs)
    assert all(call[1:] == ('owner-question-41', 'day', 'off', '41', '')
               for call in offline_backend)
    rows = row['results']
    assert [(r['_q'], r['id'], r['source']) for r in rows] == [
        (s['query'], s['query'] + '-day', 'source-' + s['query'] + '-day') for s in specs]
    text = str(content)
    for spec in specs:
        identity = spec['query'] + '-day'
        assert all(part in text for part in (
            'title-' + identity, 'https://example.invalid/' + identity,
            'source-' + identity, 'body-' + identity))
    assert [text.index('title-' + s['query'] + '-day') for s in specs] == sorted(
        text.index('title-' + s['query'] + '-day') for s in specs)
    if count == 8:
        # A compact, reproducible per-item receipt for the offline audit.
        items = [{'query': result['_q'], 'id': result['id'],
                  'source': result['source'], 'title': result['title'],
                  'model_visible': all(part in text for part in (
                      result['title'], result['url'], result['source'], result['snippet'].strip()))}
                 for result in rows]
        assert all(item['model_visible'] for item in items)
        print('BATCH_EVIDENCE ' + json.dumps({'lane': lane, 'items': items}, sort_keys=True))
    if lane == 'stream':
        assert injected == 1
        assert row['cacheSource'] == 'prefetch'


@pytest.mark.parametrize('lane', ['serial', 'stream'])
def test_duplicate_query_occurrences_and_failure_keep_order_and_identity(offline_backend, lane):
    specs = [{'query': 'duplicate', 'freshness': 'day'},
             {'query': 'duplicate', 'freshness': 'day'}]
    specs += [{'query': f'other-{i}'} for i in range(3)]
    specs += [{'query': 'failing-query'}, {'query': 'duplicate', 'freshness': 'week'},
              {'query': 'after-failure'}]
    row, content, _ = _run(_task(), {'queries': specs}, lane)
    assert Counter((call[0], call[2]) for call in offline_backend) == Counter(
        (s['query'], s.get('freshness', '')) for s in specs)
    successful = [s for s in specs if s['query'] != 'failing-query']
    identities = [s['query'] + '-' + s.get('freshness', 'default') for s in successful]
    assert [(r['_q'], r['id'], r['source']) for r in row['results']] == [
        (s['query'], identity, 'source-' + identity)
        for s, identity in zip(successful, identities)]
    text = str(content)
    assert text.index('title-duplicate-day') < text.index('Search failed for') < text.index('title-duplicate-week')
    assert text.count('title-duplicate-day') == 2
    assert 'failing-query' in text and 'title-after-failure-default' in text


def test_two_owners_are_isolated_through_the_real_search_binding(offline_backend):
    args = {'queries': [{'query': f'owner-item-{i}'} for i in range(8)]}
    with ThreadPoolExecutor(max_workers=2) as pool:
        one = pool.submit(_run, _task(41, 'zh-CN'), args, 'stream')
        two = pool.submit(_run, _task(42, 'en-US'), args, 'serial')
        first_row, first, _ = one.result()
        second_row, second, _ = two.result()
    assert Counter((call[1], call[4], call[5]) for call in offline_backend) == {
        ('owner-question-41', '41', 'zh-CN'): 8,
        ('owner-question-42', '42', 'en-US'): 8}
    assert [r['owner'] for r in first_row['results']] == ['owner-question-41'] * 8
    assert [r['owner'] for r in second_row['results']] == ['owner-question-42'] * 8
    assert 'owner-question-41' in str(first) and 'owner-question-42' not in str(first)
    assert 'owner-question-42' in str(second) and 'owner-question-41' not in str(second)
    assert 'zh-CN' in str(first) and 'en-US' not in str(first)
    assert 'en-US' in str(second) and 'zh-CN' not in str(second)


@pytest.mark.parametrize('lane', ['serial', 'stream'])
def test_cancelled_before_admission_does_not_execute_or_report_search_success(offline_backend, lane):
    task = _task()
    task['aborted'] = True
    task['_abort_reason'] = 'user_abort'
    row, content, injected = _run(task, {'queries': [
        {'query': f'cancel-{i}'} for i in range(8)]}, lane)
    assert not offline_backend and injected == 0
    assert not row.get('results')
    assert any(word in str(content).lower() for word in ('abort', 'cancel', 'stop'))


@pytest.mark.parametrize('lane', ['serial', 'stream'])
def test_existing_single_query_form_stays_supported(offline_backend, lane):
    row, content, injected = _run(_task(), {
        'query': 'legacy-single', 'freshness': 'week', 'vertical': 'off'}, lane)
    assert len(offline_backend) == 1
    assert offline_backend[0] == ('legacy-single', 'owner-question-41', 'week', 'off', '41', '')
    assert row['results'][0]['id'] == 'legacy-single-week'
    assert 'title-legacy-single-week' in str(content)
    if lane == 'stream':
        assert injected == 1


@pytest.mark.parametrize('lane', ['serial', 'stream'])
def test_mid_batch_stop_preserves_finished_work_and_skips_unstarted(
        offline_backend, monkeypatch, lane):
    """The real pipeline must not turn a stopped batch into empty success."""
    from lib.observability import InstrumentedThreadPoolExecutor
    from lib.tasks_pkg.handlers.search import _handlers

    task = _task()
    first_finished = threading.Event()
    original_backend = _handlers._load_search_backend
    original_submit = InstrumentedThreadPoolExecutor.submit
    submissions = 0

    def load():
        backend, formatter = original_backend()

        def observed(*args, **kwargs):
            result = backend._web_search_one(*args, **kwargs)
            first_finished.set()
            return result

        return SimpleNamespace(_web_search_one=observed), formatter

    def submit(pool, fn, *args, **kwargs):
        nonlocal submissions
        if pool.metric_pool == 'tool-handler-batch':
            submissions += 1
            if submissions == 3:
                assert first_finished.wait(10)
                task['aborted'] = True
                task['_abort_reason'] = 'user_abort'
        return original_submit(pool, fn, *args, **kwargs)

    monkeypatch.setattr(_handlers, '_load_search_backend', load)
    monkeypatch.setattr(InstrumentedThreadPoolExecutor, 'submit', submit)
    row, content, _ = _run(task, {'queries': [
        {'query': f'stop-{i}'} for i in range(8)]}, lane)
    assert 1 <= len(offline_backend) <= 2
    assert all(call[0] in {'stop-0', 'stop-1'} for call in offline_backend)
    assert any(word in str(content).lower() for word in ('abort', 'cancel', 'stop'))
    assert not any(result.get('_q') in {f'stop-{i}' for i in range(2, 8)}
                   for result in row.get('results') or [])
    if lane == 'serial':
        progress = [event for event in task['events']
                    if event.get('type') == 'tool_progress' and 'batchOk' in event]
        assert len(progress) == 8
        assert all(not event['batchOk'] for event in progress
                   if event['batchItem'] in {f'stop-{i}' for i in range(2, 8)})


@pytest.mark.parametrize('lane', ['serial', 'stream'])
def test_eight_original_records_survive_owner_scoped_canonical_retention(offline_backend, lane):
    from lib.tool_results.tool_result_artifacts import ToolResultArtifactRepository

    task = _task()
    specs = [{'query': f'retained-{i}', 'freshness': 'day'} for i in range(8)]
    row, _content, _ = _run(task, {'queries': specs}, lane)
    evidence = row['toolResultEvidence']
    assert evidence['retentionCoverage'] == 'complete'
    repository = ToolResultArtifactRepository()
    record = repository.read_range(user_id=41, artifact_ref=evidence['artifactRef'], limit=8192)
    observations = json.loads(record['content'])['observations']
    assert [item['query'] for item in observations] == [s['query'] for s in specs]
    assert [(item['results'][0]['id'], item['results'][0]['source'])
            for item in observations] == [
        (s['query'] + '-day', 'source-' + s['query'] + '-day') for s in specs]
    assert repository.read_range(user_id=42, artifact_ref=evidence['artifactRef']) is None


@pytest.mark.parametrize('lane', ['serial', 'stream'])
def test_completion_order_does_not_change_model_or_display_order(offline_backend, monkeypatch, lane):
    from lib.tasks_pkg.handlers.search import _handlers

    original_backend = _handlers._load_search_backend
    last_completed = threading.Event()
    completed = []
    lock = threading.Lock()

    def load():
        backend, formatter = original_backend()

        def reordered(query, *args, **kwargs):
            if query == 'ordered-0':
                assert last_completed.wait(10), 'eligible last occurrence never started'
            result = backend._web_search_one(query, *args, **kwargs)
            with lock:
                completed.append(query)
            if query == 'ordered-7':
                last_completed.set()
            return result

        return SimpleNamespace(_web_search_one=reordered), formatter

    monkeypatch.setattr(_handlers, '_load_search_backend', load)
    specs = [{'query': f'ordered-{i}'} for i in range(8)]
    row, content, _ = _run(_task(), {'queries': specs}, lane)
    assert completed.index('ordered-7') < completed.index('ordered-0')
    assert [result['_q'] for result in row['results']] == [s['query'] for s in specs]
    positions = [str(content).index('title-' + s['query'] + '-default') for s in specs]
    assert positions == sorted(positions)
