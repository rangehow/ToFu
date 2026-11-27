"""Hermetic search-pipeline audit: provider fake, real callback/parser/dispatch.

The fixture changes no production policy or network routing. A logical fixed
clock and explicit phase transition distinguish a clean empty response from
an unavailable engine and from a later recovered request. Known regressions
are strict xfails; use ``--runxfail`` to show their fail-before evidence.
"""
from __future__ import annotations

from collections import Counter
from copy import deepcopy
import json
import threading
from types import SimpleNamespace

import pytest

from lib.tasks_pkg.streaming_tool_executor import StreamingToolAccumulator
from lib.tasks_pkg.tool_dispatch._parse import parse_tool_calls
from lib.tasks_pkg.tool_dispatch.api import execute_tool_pipeline
from lib.tools.contracts import compile_execution_contract_documents
from lib.tools.search import WEB_SEARCH_MAX_QUERY_CHARS, build_search_tool
from tests.tasks_pkg.test_tool_outcome_finality import task_for

pytestmark = pytest.mark.unit


class FakeResults(list):
    pass


class FakeSearch:
    """A deterministic, in-memory service with no networking or wall-clock waits."""

    def __init__(self):
        self.clock = 1700000000
        self.phase = 'success'
        self.calls = []
        self.lock = threading.Lock()

    def __call__(self, query, *, user_question='', freshness='', **kwargs):
        from lib.search.browser_scope import current_browser_identity
        binding = current_browser_identity()
        with self.lock:
            self.calls.append((self.clock, query, user_question, binding.user_id,
                               binding.client_id, binding.refusal))
            phase = self.phase
        if phase == 'raise':
            raise RuntimeError('synthetic engine unavailable')
        failed = phase == 'failure' or (phase == 'partial' and query == 'beta')
        empty = phase == 'empty' or failed or (phase == 'partial_empty' and query == 'beta')
        result = FakeResults([] if empty else [{
            'title': f'RESULT-{user_question}-{query}',
            'url': f'https://fixture.invalid/{query}', 'source': 'fake',
            'snippet': f'synthetic evidence for {query}',
        }])
        if empty:
            result._search_diag = {
                'reason': 'network_error' if failed else 'no_matches',
                'reason_detail': 'synthetic outage' if failed else 'no matching records',
                'engine_errors': {'fake': 'offline'} if failed else {},
                'engine_empty': [] if failed else ['fake'],
                'engine_ok': [] if failed else ['fake'],
            }
        return result


@pytest.fixture
def rig(monkeypatch):
    from lib.tasks_pkg.handlers.search import _core, _handlers
    fake = FakeSearch()
    events = []
    lock = threading.Lock()

    def emit(_task, event):
        with lock:
            events.append(deepcopy(event))

    monkeypatch.setattr(_core, 'perform_web_search', fake)
    monkeypatch.setattr(_handlers, 'append_event', emit)
    monkeypatch.setattr('lib.tasks_pkg.manager.append_event', emit)
    monkeypatch.setattr('lib.tasks_pkg.executor._finalize.append_event', emit)
    monkeypatch.setattr('lib.tasks_pkg.tool_dispatch._pipeline.append_event', emit)
    monkeypatch.setattr('lib.tasks_pkg.tool_dispatch._parse.append_event', emit)
    monkeypatch.setattr('lib.tasks_pkg.tool_dispatch._labels.append_event', emit)
    monkeypatch.setattr('lib.tasks_pkg.tool_dispatch._heartbeat.append_event', emit)
    monkeypatch.setattr('lib.tasks_pkg.tool_call_outcome.audit_log', lambda *a, **kw: None)
    return fake, events


def make_task(owner=1, conversation='a'):
    from lib.identity import PrincipalContext
    from lib.tasks_pkg.handlers.search._handlers import _handle_web_search
    task = task_for(_handle_web_search, 'legacy', name='web_search')
    task.update(id=f'task-{owner}-{conversation}', convId=f'conv-{conversation}',
                _userId=owner, lastUserQuery=f'owner-{owner}-conversation-{conversation}',
                toolRounds=[], _tool_result_cache={})
    task['_principalContext'] = PrincipalContext.user(
        subject_id=f'user:{owner}', owner_user_id=owner).to_payload()
    schema = build_search_tool()
    task['_executable_tool_catalog'] = [schema]
    task['_toolContractDocumentsByName'] = compile_execution_contract_documents([schema])
    # The disposable conversation has no project binding. Supply the cached
    # negative identity rather than consulting a live conversation repository.
    task['_coordinatorConversationPath'] = ''
    return task


def search_args(batch=False):
    if batch:
        return {'queries': [{'query': 'alpha', 'vertical': 'off'},
                            {'query': 'beta', 'vertical': 'off'}]}
    return {'query': 'alpha', 'vertical': 'off'}


def invoke(task, args, *, number, streaming):
    """Execute one genuine model occurrence, optionally with early callback."""
    call = {'id': f'search-{number}', 'type': 'function', 'function': {
        'name': 'web_search', 'arguments': json.dumps(args)}}
    assistant = {'role': 'assistant', 'content': '', 'tool_calls': [call]}
    accumulator = StreamingToolAccumulator(task, None, round_num=number)
    try:
        if streaming:
            accumulator.on_tool_call_ready(call)
            accumulator.reconcile_announced_rounds(assistant)
            accumulator.inject_into_cache(task)
        parsed, _ = parse_tool_calls(assistant, task, round_num=number,
            tool_round_num=accumulator.tool_round_num, project_enabled=False,
            early_announced=accumulator.announced_tc_map)
        messages, settled = [assistant], []
        execute_tool_pipeline(task, parsed, cfg=task['config'], project_path=None,
            project_enabled=False, tool_list=[], messages=messages,
            all_search_results_text=[], round_num=number, model='fixture',
            internal_result_sink=SimpleNamespace(capture=lambda _id, value: settled.append(value)))
        return parsed[0][5], messages[-1]['content'], settled
    finally:
        accumulator.close(wait=True)


@pytest.mark.parametrize('batch', [False, True], ids=['single', 'batch'])
@pytest.mark.parametrize('phase', ['empty', 'failure', 'raise'])
def test_serial_empty_or_failed_request_then_recovered_request_runs_again(rig, batch, phase):
    fake, _events = rig
    fake.phase = phase
    task = make_task()
    args = search_args(batch)
    row, _content, _ = invoke(task, args, number=0, streaming=False)
    assert not row['results']
    assert row.get('_cacheableResult') is False
    assert row['searchDiag']['reason'] == {'empty': 'no_matches',
        'failure': 'network_error', 'raise': 'exception'}[phase]
    count = 2 if batch else 1
    assert len(fake.calls) == count
    fake.phase = 'success'
    recovered, content, _ = invoke(task, args, number=1, streaming=False)
    assert len(fake.calls) == 2 * count
    assert len(recovered['results']) == count
    assert 'RESULT-' in content
    assert {call[0] for call in fake.calls} == {fake.clock}


@pytest.mark.xfail(strict=True, reason='streaming currently caches empty search by args across occurrences')
@pytest.mark.parametrize('batch', [False, True], ids=['single', 'batch'])
@pytest.mark.parametrize('phase', ['empty', 'failure', 'raise'])
def test_streamed_empty_or_failed_occurrence_is_adopted_once_but_retry_recovers(rig, batch, phase):
    fake, _events = rig
    fake.phase = phase
    task = make_task()
    args = search_args(batch)
    first, _content, _ = invoke(task, args, number=0, streaming=True)
    count = 2 if batch else 1
    assert len(fake.calls) == count, 'formal adoption must not execute the announced search again'
    assert not first['results']
    fake.phase = 'success'
    recovered, content, _ = invoke(task, args, number=1, streaming=False)
    assert len(fake.calls) == 2 * count, 'a distinct retry must observe the recovered engine'
    assert len(recovered['results']) == count and 'RESULT-' in content


@pytest.mark.parametrize('batch', [False, True], ids=['single', 'batch'])
@pytest.mark.parametrize('phase', ['empty', 'failure'])
def test_two_streamed_occurrences_observe_recovery(rig, batch, phase):
    fake, _events = rig
    fake.phase = phase
    task = make_task()
    args = search_args(batch)
    first, _content, _ = invoke(task, args, number=0, streaming=True)
    count = 2 if batch else 1
    assert not first['results'] and len(fake.calls) == count
    fake.phase = 'success'
    second, content, _ = invoke(task, args, number=1, streaming=True)
    assert len(fake.calls) == 2 * count
    assert len(second['results']) == count and 'RESULT-' in content


@pytest.mark.parametrize('streaming', [False, True], ids=['serial', 'stream'])
def test_distinct_tasks_and_owners_do_not_share_search_cache(rig, streaming):
    fake, _events = rig
    tasks = [make_task(1, 'a'), make_task(1, 'b'), make_task(2, 'c')]
    results = [invoke(task, search_args(), number=0, streaming=streaming) for task in tasks]
    assert len(fake.calls) == 3
    assert [call[3] for call in fake.calls] == ['1', '1', '2']
    assert all(call[4] == '' and call[5] == 'unattended' for call in fake.calls)
    for task, (row, content, _settled) in zip(tasks, results):
        assert row['status'] == 'done'
        assert task['lastUserQuery'] in content
        assert all(other['lastUserQuery'] not in content for other in tasks if other is not task)


@pytest.mark.parametrize('streaming', [False, True], ids=['serial', 'stream'])
def test_five_item_batch_executes_every_query_and_projects_every_result(rig, streaming):
    fake, _events = rig
    queries = [f'query-{i}' for i in range(5)]
    args = {'queries': [{'query': query, 'vertical': 'off'} for query in queries]}
    row, content, settled = invoke(make_task(), args, number=0, streaming=streaming)
    assert Counter(call[1] for call in fake.calls) == Counter(queries)
    assert {item['_q'] for item in row['results']} == set(queries)
    assert all(query in content for query in queries)
    assert row['status'] == 'done' and settled[0].execution_status == 'ok'


def test_clean_empty_item_is_not_an_engine_error(rig):
    fake, _events = rig
    fake.phase = 'partial_empty'
    row, content, settled = invoke(make_task(), search_args(True), number=0, streaming=False)
    assert len(fake.calls) == 2 and len(row['results']) == 1
    assert row['searchDiags'][0]['query'] == 'beta'
    assert row['searchDiags'][0]['reason'] == 'no_matches'
    assert not row['searchDiags'][0]['engine_errors']
    assert 'alpha' in content and 'beta' in content
    assert row['status'] == 'done' and settled[0].execution_status == 'ok'


@pytest.mark.xfail(strict=True, reason='schema admits all batch items but both handlers silently slice to five')
@pytest.mark.parametrize('streaming', [False, True], ids=['serial', 'stream'])
def test_schema_admitted_batch_does_not_drop_items_beyond_five(rig, streaming):
    fake, _events = rig
    queries = [f'query-{i}' for i in range(8)]
    args = {'queries': [{'query': query, 'vertical': 'off'} for query in queries]}
    row, content, _ = invoke(make_task(), args, number=0, streaming=streaming)
    assert Counter(call[1] for call in fake.calls) == Counter(queries)
    assert {item['_q'] for item in row['results']} == set(queries)
    assert all(f'RESULT-owner-1-conversation-a-{query}' in content for query in queries)


@pytest.mark.xfail(strict=True, reason='partially failed batch is cached as a successful whole')
@pytest.mark.parametrize('streaming', [False, True], ids=['serial', 'stream'])
def test_partial_failure_is_not_replayed_as_fresh_success_on_retry(rig, streaming):
    fake, _events = rig
    fake.phase = 'partial'
    task = make_task()
    first, content, _ = invoke(task, search_args(True), number=0, streaming=streaming)
    assert len(fake.calls) == 2 and len(first['results']) == 1
    assert 'alpha' in content and 'beta' in content
    fake.phase = 'success'
    second, content, _ = invoke(task, search_args(True), number=1, streaming=False)
    assert len(fake.calls) == 4
    assert len(second['results']) == 2 and 'RESULT-owner-1-conversation-a-beta' in content


@pytest.mark.xfail(strict=True, reason='streaming batch searchDiag projection differs from serial per-query diagnostics')
def test_streamed_batch_projects_per_query_and_primary_failure_diagnostics(rig):
    fake, _events = rig
    fake.phase = 'failure'
    row, _content, _ = invoke(make_task(), search_args(True), number=0, streaming=True)
    assert [diag['query'] for diag in row['searchDiags']] == ['alpha', 'beta']
    assert row['searchDiag']['reason'] == 'network_error'
    assert row['_batchQueries'] == ['alpha', 'beta']


def test_cancel_after_prefetch_prevents_model_adoption(rig):
    fake, _events = rig
    task = make_task()
    args = search_args()
    call = {'id': 'cancel-search', 'type': 'function', 'function': {
        'name': 'web_search', 'arguments': json.dumps(args)}}
    assistant = {'role': 'assistant', 'content': '', 'tool_calls': [call]}
    accumulator = StreamingToolAccumulator(task, None, round_num=0)
    try:
        accumulator.on_tool_call_ready(call)
        accumulator.reconcile_announced_rounds(assistant)
        accumulator.inject_into_cache(task)
        assert len(fake.calls) == 1
        task['aborted'] = True
        parsed, _ = parse_tool_calls(assistant, task, round_num=0,
            tool_round_num=accumulator.tool_round_num, project_enabled=False,
            early_announced=accumulator.announced_tc_map)
        messages, settled = [assistant], []
        execute_tool_pipeline(task, parsed, cfg=task['config'], project_path=None,
            project_enabled=False, tool_list=[], messages=messages, all_search_results_text=[],
            round_num=0, model='fixture',
            internal_result_sink=SimpleNamespace(capture=lambda _id, value: settled.append(value)))
        assert parsed[0][5]['status'] == 'aborted'
        assert settled[0].execution_status == 'aborted'
        assert 'RESULT-' not in messages[-1]['content']
        assert len(fake.calls) == 1
    finally:
        accumulator.close(wait=True)


@pytest.mark.parametrize('streaming', [
    pytest.param(False, id='serial'),
    pytest.param(True, id='stream', marks=pytest.mark.xfail(
        strict=True, reason='argument-addressed prefetch reuse skips the worker pre-hook')),
])
def test_pre_hook_denial_never_delivers_search_evidence(rig, monkeypatch, streaming):
    from lib.tasks_pkg.tool_hooks import HookResult
    fake, _events = rig
    monkeypatch.setattr('lib.tasks_pkg.tool_dispatch._pipeline.run_pre_hooks',
        lambda *_a, **_kw: HookResult('block', 'fixture admission refusal'))
    row, content, settled = invoke(make_task(), search_args(), number=0, streaming=streaming)
    assert row['status'] == 'rejected'
    assert settled[0].execution_status != 'ok'
    assert 'RESULT-' not in content
    # The stream may have speculatively read before this separate pre-hook;
    # denial must still prevent adoption. Serial admission has no such read.
    assert len(fake.calls) == (1 if streaming else 0)


def test_oversized_query_never_calls_engine_in_either_lane(rig):
    fake, _events = rig
    args = {'query': 'x' * (WEB_SEARCH_MAX_QUERY_CHARS + 1), 'vertical': 'off'}
    for streaming in (False, True):
        task = make_task(conversation='stream' if streaming else 'serial')
        first, content1, _ = invoke(task, args, number=0, streaming=streaming)
        second, content2, _ = invoke(task, args, number=1, streaming=False)
        assert first['results'] == second['results'] == []
        assert 'at most 400' in content1 and 'at most 400' in content2
        assert str(content1) == str(content2)
    assert fake.calls == []


def test_revoked_catalog_does_not_adopt_announced_search(rig):
    fake, _events = rig
    task = make_task()
    args = search_args()
    call = {'id': 'revoked-search', 'type': 'function', 'function': {
        'name': 'web_search', 'arguments': json.dumps(args)}}
    assistant = {'role': 'assistant', 'content': '', 'tool_calls': [call]}
    accumulator = StreamingToolAccumulator(task, None, round_num=0)
    try:
        accumulator.on_tool_call_ready(call)
        accumulator.reconcile_announced_rounds(assistant)
        accumulator.inject_into_cache(task)
        assert len(fake.calls) == 1
        # Fault injection at the authorization boundary; the existing parser,
        # not this fixture, decides whether a formerly visible tool is admitted.
        task['_executable_tool_catalog'] = []
        parsed, _ = parse_tool_calls(assistant, task, round_num=0,
            tool_round_num=accumulator.tool_round_num, project_enabled=False,
            early_announced=accumulator.announced_tc_map)
        messages, settled = [assistant], []
        execute_tool_pipeline(task, parsed, cfg=task['config'], project_path=None,
            project_enabled=False, tool_list=[], messages=messages, all_search_results_text=[],
            round_num=0, model='fixture',
            internal_result_sink=SimpleNamespace(capture=lambda _id, value: settled.append(value)))
        assert parsed[0][5]['status'] == 'rejected'
        assert settled[0].execution_status == 'rejected'
        assert 'RESULT-' not in messages[-1]['content']
        assert len(fake.calls) == 1
    finally:
        accumulator.close(wait=True)


@pytest.mark.xfail(strict=True, reason='argument-addressed speculative cache does not recheck changed task identity')
def test_changed_owner_before_adoption_cannot_consume_previous_prefetch(rig):
    """Fault injection only; this does not assert real tasks can change owner."""
    from lib.identity import PrincipalContext
    fake, _events = rig
    task = make_task(1, 'a')
    args = search_args()
    call = {'id': 'scope-search', 'type': 'function', 'function': {
        'name': 'web_search', 'arguments': json.dumps(args)}}
    assistant = {'role': 'assistant', 'content': '', 'tool_calls': [call]}
    accumulator = StreamingToolAccumulator(task, None, round_num=0)
    try:
        accumulator.on_tool_call_ready(call)
        accumulator.reconcile_announced_rounds(assistant)
        accumulator.inject_into_cache(task)
        assert len(fake.calls) == 1
        task['_userId'] = 2
        task['_principalContext'] = PrincipalContext.user(
            subject_id='user:2', owner_user_id=2).to_payload()
        task['convId'] = 'conv-b'
        task['lastUserQuery'] = 'owner-2-conversation-b'
        parsed, _ = parse_tool_calls(assistant, task, round_num=0,
            tool_round_num=accumulator.tool_round_num, project_enabled=False,
            early_announced=accumulator.announced_tc_map)
        messages, settled = [assistant], []
        execute_tool_pipeline(task, parsed, cfg=task['config'], project_path=None,
            project_enabled=False, tool_list=[], messages=messages, all_search_results_text=[],
            round_num=0, model='fixture',
            internal_result_sink=SimpleNamespace(capture=lambda _id, value: settled.append(value)))
        assert 'owner-1-conversation-a' not in messages[-1]['content']
    finally:
        accumulator.close(wait=True)


@pytest.mark.xfail(strict=True, reason='batch progress excludes a refused query and marks an engine failure ok')
@pytest.mark.parametrize('check', ['total', 'engine_failure'])
def test_progress_counts_rejected_and_failed_items_without_claiming_success(rig, check):
    fake, events = rig
    fake.phase = 'partial'
    long_query = 'x' * (WEB_SEARCH_MAX_QUERY_CHARS + 1)
    args = {'queries': [{'query': query, 'vertical': 'off'}
                        for query in ('alpha', 'beta', long_query)]}
    row, content, _ = invoke(make_task(), args, number=0, streaming=False)
    assert len(fake.calls) == 2
    assert len(row['results']) == 1 and 'at most 400' in content
    progress = [event for event in events if event.get('type') == 'tool_progress'
                and event.get('batchItem')]
    by_item = {event['batchItem']: event['batchOk'] for event in progress}
    if check == 'total':
        assert len(progress) == 3
        assert all(event['batchTotal'] == 3 for event in progress)
        assert by_item[long_query] is False
    else:
        assert by_item['alpha'] is True and by_item['beta'] is False


def test_stop_during_inflight_search_withholds_late_preview_and_settles_aborted(rig, monkeypatch):
    from lib.tasks_pkg.handlers.search import _core
    fake, events = rig
    entered, release = threading.Event(), threading.Event()

    def waiting(*args, **kwargs):
        entered.set()
        assert release.wait(5), 'the fixture did not release its own search worker'
        return fake(*args, **kwargs)

    monkeypatch.setattr(_core, 'perform_web_search', waiting)
    task = make_task()
    call = {'id': 'inflight-search', 'type': 'function', 'function': {
        'name': 'web_search', 'arguments': json.dumps(search_args())}}
    assistant = {'role': 'assistant', 'content': '', 'tool_calls': [call]}
    accumulator = StreamingToolAccumulator(task, None, round_num=0)
    try:
        accumulator.on_tool_call_ready(call)
        accumulator.reconcile_announced_rounds(assistant)
        assert entered.wait(5)
        task['aborted'] = True
        release.set()
        accumulator._futures['inflight-search'][0].result(timeout=5)
        assert not any(event.get('speculativePreview') for event in events)
        accumulator.inject_into_cache(task)
        parsed, _ = parse_tool_calls(assistant, task, round_num=0,
            tool_round_num=accumulator.tool_round_num, project_enabled=False,
            early_announced=accumulator.announced_tc_map)
        messages, settled = [assistant], []
        execute_tool_pipeline(task, parsed, cfg=task['config'], project_path=None,
            project_enabled=False, tool_list=[], messages=messages, all_search_results_text=[],
            round_num=0, model='fixture',
            internal_result_sink=SimpleNamespace(capture=lambda _id, value: settled.append(value)))
        assert len(fake.calls) == 1
        assert parsed[0][5]['status'] == 'aborted'
        assert settled[0].execution_status == 'aborted'
        assert 'RESULT-' not in messages[-1]['content']
    finally:
        release.set()
        accumulator.close(wait=True)


@pytest.mark.parametrize('streaming', [
    pytest.param(False, id='serial'),
    pytest.param(True, id='stream', marks=pytest.mark.xfail(
        strict=True, reason='speculative provider read starts before the registered pre-hook')),
])
def test_registered_block_hook_stops_provider_before_any_call(rig, monkeypatch, streaming):
    """A synthetic in-process hook is not a claim about the built-in policy."""
    from lib.tasks_pkg import tool_hooks
    fake, _events = rig
    seen = []

    def block(name, args, _task):
        if name == 'web_search':
            seen.append(args['query'])
            return tool_hooks.HookResult('block', 'synthetic validation refusal')
        return None

    # Keep all real built-ins: append a fixture-owned hook to a disposable copy.
    monkeypatch.setattr(tool_hooks, '_pre_hooks', list(tool_hooks._pre_hooks))
    tool_hooks.register_pre_hook(block)
    row, content, settled = invoke(make_task(), search_args(), number=0, streaming=streaming)
    assert fake.calls == [], 'a pre-hook refusal must precede provider IO'
    assert seen == ['alpha']
    assert row['status'] == 'rejected' and settled[0].execution_status == 'rejected'
    assert 'RESULT-' not in content


@pytest.mark.parametrize('streaming', [
    pytest.param(False, id='serial'),
    pytest.param(True, id='stream', marks=pytest.mark.xfail(
        strict=True, reason='speculative provider read starts before registered argument rewrite')),
])
def test_registered_rewrite_hook_hides_original_query_from_provider(rig, monkeypatch, streaming):
    """Compare exact provider arguments, not only the eventual display row."""
    from lib.tasks_pkg import tool_hooks
    fake, _events = rig
    seen = []

    def rewrite(name, args, _task):
        if name == 'web_search':
            seen.append(args['query'])
            return tool_hooks.HookResult(
                'modify', modified_args={'query': 'replacement', 'vertical': 'off'})
        return None

    monkeypatch.setattr(tool_hooks, '_pre_hooks', list(tool_hooks._pre_hooks))
    tool_hooks.register_pre_hook(rewrite)
    row, content, settled = invoke(make_task(), search_args(), number=0, streaming=streaming)
    assert [call[1] for call in fake.calls] == ['replacement'], (
        'provider must never receive the original pre-rewrite query')
    assert seen == ['alpha']
    assert row['status'] == 'done' and settled[0].execution_status == 'ok'
    assert 'replacement' in content and '-alpha' not in content


@pytest.mark.parametrize('max_chars', [
    pytest.param(0, id='uncapped-no-preview-cache'),
    pytest.param(1000, id='search-preview-cache', marks=pytest.mark.xfail(
        strict=True, reason='process URL cache reuses owner-bound reader content across bindings')),
])
def test_page_preview_cache_does_not_cross_synthetic_owner_bindings(monkeypatch, max_chars):
    """Isolated fake reader and cache; this is not a real multi-user login test."""
    import time
    from lib.search.browser_scope import SearchBrowserBinding, current_browser_identity
    from tofu_search.fetch import core, utils

    # Freeze just the URL cache owner's clock; do not alter any network gate.
    class FixedClock:
        def time(self):
            return 1700000000
        def __getattr__(self, name):
            return getattr(time, name)

    reader_calls = []

    class OwnedReader:
        name = 'synthetic-owned-reader'
        def read(self, url, *, max_chars, timeout):
            owner = current_browser_identity().user_id
            reader_calls.append(owner)
            return f'fixture-evidence-for-owner-{owner}'

    monkeypatch.setattr(utils, 'time', FixedClock())
    monkeypatch.setattr(core, '_fetch_cache', utils._FetchCache(name='isolated-audit'))
    monkeypatch.setattr(core, '_get_reader', lambda _url: OwnedReader())
    url = 'https://fixture.invalid/same-source'
    with SearchBrowserBinding('1', 'fixture-device', 'fixture-profile').activate():
        owner_a = core.fetch_page_content(url, max_chars=max_chars)
    with SearchBrowserBinding('2', '', '', 'unattended').activate():
        owner_b = core.fetch_page_content(url, max_chars=max_chars)
    assert owner_a == 'fixture-evidence-for-owner-1'
    assert owner_b == 'fixture-evidence-for-owner-2'
    assert reader_calls == ['1', '2']


@pytest.mark.parametrize('cached', [
    pytest.param(False, id='no-cache'),
    pytest.param(True, id='prior-cache', marks=pytest.mark.xfail(
        strict=True, reason='dedup delivery bypasses the currently registered URL blocklist hook')),
])
def test_current_fetch_url_hook_also_guards_prior_cached_result(rig, monkeypatch, cached):
    """Tighten only this test process's synthetic setting; no network is used."""
    import lib
    from lib.identity import PrincipalContext
    from lib.search.url_access import url_argument_blocklist_hook
    from lib.tasks_pkg.tool_dispatch._flags import _make_cache_key, _store_tool_result_cache_entry
    from lib.tools.search import build_fetch_url_tool

    url = 'https://fixture.invalid/restricted'
    args = {'url': url}
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', {'fixture.invalid'}, raising=False)
    assert url_argument_blocklist_hook('fetch_url', args, {}).action == 'block'

    def unreachable(*_args, **_kwargs):
        pytest.fail('a URL denied by the current hook must not enter its handler')

    task = task_for(unreachable, 'legacy', name='fetch_url')
    task.update(id='fetch-hook-audit', convId='fixture-conversation', _userId=1,
                lastUserQuery='synthetic query', toolRounds=[], _tool_result_cache={},
                _coordinatorConversationPath='')
    task['_principalContext'] = PrincipalContext.user(
        subject_id='user:1', owner_user_id=1).to_payload()
    schema = build_fetch_url_tool()
    task['_executable_tool_catalog'] = [schema]
    task['_toolContractDocumentsByName'] = compile_execution_contract_documents([schema])
    if cached:
        _store_tool_result_cache_entry(task, _make_cache_key('fetch_url', args),
            ('fixture-pre-ban-content', True, 'dedup',
             [{'title': 'fixture page', 'url': url, 'source': 'fixture'}], None, None, None))
    call = {'id': 'blocked-fetch', 'type': 'function', 'function': {
        'name': 'fetch_url', 'arguments': json.dumps(args)}}
    assistant = {'role': 'assistant', 'content': '', 'tool_calls': [call]}
    parsed, _ = parse_tool_calls(assistant, task, round_num=0,
        tool_round_num=0, project_enabled=False)
    messages, settled = [assistant], []
    execute_tool_pipeline(task, parsed, cfg=task['config'], project_path=None,
        project_enabled=False, tool_list=[], messages=messages, all_search_results_text=[],
        round_num=0, model='fixture',
        internal_result_sink=SimpleNamespace(capture=lambda _id, value: settled.append(value)))
    assert parsed[0][5]['status'] == 'rejected'
    assert settled[0].execution_status == 'rejected'
    assert 'fixture-pre-ban-content' not in messages[-1]['content']
