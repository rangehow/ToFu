"""Paper batch search/fetch emit shared per-item progress through the real adapters.

The chat ``web_search`` handler publishes one ``tool_progress`` frame per batch
item (``batchItem`` / ``batchDone`` / ``batchTotal`` / ``batchOk``).  Paper's
``execute_paper_tool`` called ``run_batch_concurrent`` without an ``on_item``
reporter, so its report/QA/Deepen and research adapters exposed only
``tool_start``/``tool_done``: the retained batch counter never advanced while a
batch was running.

These tests drive the REAL task/research adapters, the REAL
``execute_paper_tool`` and the shared ordered runner with a synthetic
no-network backend.  They pin the producer half of the cross-owner contract:
one frame per ORIGINAL occurrence (including empty/invalid/refused ones),
constant ``batchTotal``, unique monotonic completion ordinals, truthful
``batchOk`` for provider failures/diagnostics/cancellation, exact round/call
identity, and no new batch cap.
"""

from __future__ import annotations

import json
import threading

import pytest

from lib.agent_loop.agent_loop import AbortSignal
from lib.paper import tools
from lib.tools.result_value import tool_result_failure_verdict

pytestmark = pytest.mark.unit


class FakeSearch:
    """Synthetic search backend; no network, deterministic outcomes."""

    def __init__(self, outcomes=None, *, on_search=None):
        self.calls = []
        self.outcomes = dict(outcomes or {})
        self.on_search = on_search
        self.lock = threading.Lock()

    def search(self, query, user_question, freshness, vertical='auto'):
        with self.lock:
            self.calls.append((query, freshness, vertical))
        if self.on_search is not None:
            self.on_search(query)
        outcome = self.outcomes.get((query, freshness))
        if isinstance(outcome, Exception):
            raise outcome
        if outcome is not None:
            return outcome
        return ([{'title': f'{query}|{freshness}|{vertical}'}], None, None, None)

    def backend(self):
        return tools.PaperSearchBackend(
            web_search_one=self.search,
            fetch_url_one=lambda *args, **kwargs: None,
            format_search_response=(
                lambda results, **kwargs: results[0]['title'] if results else 'EMPTY'),
            format_search_display=lambda results: [dict(row) for row in results],
            format_fetch_display=lambda *args: {},
            vertical_header_for_llm=lambda result: '',
            vertical_to_sse_payload=lambda result: None,
        )


class FakeFetch:
    def __init__(self, *, fail=(), handled=()):
        self.calls = []
        self.fail = set(fail)
        self.handled = set(handled)
        self.lock = threading.Lock()

    def fetch(self, url, user_question, fetch_reason=''):
        with self.lock:
            self.calls.append(url)
        if url in self.fail:
            raise RuntimeError('controlled fetch failure')
        if url in self.handled:
            return {
                'url': url, 'page_content': None, 'is_pdf': False,
                'raw_chars': 0, 'filtered_chars': 0,
                'error_msg': 'controlled handled failure',
            }
        return {
            'url': url, 'page_content': f'content:{url}', 'is_pdf': False,
            'raw_chars': 10, 'filtered_chars': 10, 'error_msg': None,
        }

    def backend(self):
        return tools.PaperSearchBackend(
            web_search_one=lambda *args, **kwargs: None,
            fetch_url_one=self.fetch,
            format_search_response=lambda *args, **kwargs: '',
            format_search_display=lambda results: [],
            format_fetch_display=lambda item, short: {
                'url': item['url'], 'error': item.get('error_msg')},
            vertical_header_for_llm=lambda result: '',
            vertical_to_sse_payload=lambda result: None,
        )


def invoke_task(monkeypatch, backend, args, *, name='web_search',
                contracts=True, abort=None):
    monkeypatch.setattr(tools, 'load_paper_search_backend', backend.backend)
    shim = {}
    if contracts:
        _, documents = tools.freeze_paper_tool_epoch(
            tools.build_research_tool_schemas())
        shim['_toolContractDocumentsByName'] = documents
    task = {'round_counter': 0, 'tool_rounds': []}
    messages, events = [], []
    execute = tools.make_paper_task_tool_executor(
        task, messages, user_question='paper context',
        abort_signal=abort or threading.Event(), exec_shim=shim,
        result_budget=tools.PaperToolResultBudgetV2(),
        paper_tool_executor=tools.execute_paper_tool,
        on_tool_event=events.append, log_prefix='[Paper:Test]',
    )
    call = {'id': 'batch-call', 'function': {
        'name': name, 'arguments': json.dumps(args)}}
    return execute, call, task, messages, events


def invoke_research(monkeypatch, backend, args, *, name='web_search',
                    abort=None):
    monkeypatch.setattr(tools, 'load_paper_search_backend', backend.backend)
    messages, events = [], []
    execute = tools.make_research_tool_executor(
        messages, user_question='research context',
        abort_signal=(AbortSignal.from_event(abort) if abort
                      else AbortSignal.never()),
        result_budget=tools.PaperToolResultBudgetV2(),
        on_tool_event=events.append, log_prefix='[Paper:Test]',
    )
    call = {'id': 'research-call', 'function': {
        'name': name, 'arguments': json.dumps(args)}}
    return execute, call, messages, events


def progress(events):
    return [event for event in events if event.get('type') == 'tool_progress']

def test_partial_failure_emits_one_truthful_frame_per_original_occurrence(monkeypatch):
    fake = FakeSearch({
        ('beta', ''): RuntimeError('controlled provider failure'),
    })
    execute, call, task, messages, events = invoke_task(
        monkeypatch, fake, {'queries': [
            {'query': 'alpha', 'vertical': 'off'},
            {'query': 'beta', 'vertical': 'off'},
        ]})
    execute(0, call)

    frames = progress(events)
    assert len(frames) == 2, events
    ordered = sorted(frames, key=lambda event: event['batchDone'])
    assert [event['batchDone'] for event in ordered] == [1, 2]
    assert all(event['batchTotal'] == 2 for event in frames)
    start = next(event for event in events if event['type'] == 'tool_start')
    done = next(event for event in events if event['type'] == 'tool_done')
    assert all(event['roundNum'] == start['roundNum'] == done['roundNum']
               == 1 for event in frames)
    assert all(event['toolCallId'] == start['toolCallId'] == 'batch-call'
               for event in frames)
    assert all(event['toolName'] == 'web_search' for event in frames)
    outcomes = {event['batchItem']: event['batchOk'] for event in frames}
    assert outcomes == {'item 1': True, 'item 2': False}
    assert 'item 1' in next(
        event for event in frames if event['batchItem'] == 'item 1')['detail']
    failed_detail = next(
        event for event in frames if event['batchItem'] == 'item 2')['detail']
    assert 'item 2' in failed_detail and 'failed' in failed_detail
    assert events.index(done) > max(events.index(event) for event in frames)
    assert [row['_q'] for row in done['results']] == ['alpha']
    assert 'beta' in done['toolContent'] and 'failed' in done['toolContent']
    assert done['status'] == 'done'


def test_duplicate_labels_and_one_failure_keep_distinct_ordinals(monkeypatch):
    fake = FakeSearch({
        ('same', 'week'): RuntimeError('controlled duplicate failure'),
    })
    execute, call, task, messages, events = invoke_task(
        monkeypatch, fake, {'queries': [
            {'query': 'same', 'freshness': 'day', 'vertical': 'off'},
            {'query': 'repeat', 'vertical': 'off'},
            {'query': 'same', 'freshness': 'week', 'vertical': 'off'},
        ]})
    execute(0, call)

    frames = progress(events)
    assert len(frames) == 3
    assert sorted(event['batchDone'] for event in frames) == [1, 2, 3]
    assert all(event['batchTotal'] == 3 for event in frames)
    details = sorted(event['detail'] for event in frames)
    assert any('item 1' in detail for detail in details)
    assert any('item 3' in detail for detail in details)
    assert {event['batchItem'] for event in frames} == {
        'item 1', 'item 2', 'item 3'}
    failed = [event for event in frames if not event['batchOk']]
    assert len(failed) == 1 and failed[0]['batchItem'] == 'item 3'
    assert 'item 3' in failed[0]['detail'] and 'failed' in failed[0]['detail']
    done = next(event for event in events if event['type'] == 'tool_done')
    assert [(row['_queryIndex'], row['_q']) for row in done['results']] == [
        (0, 'same'), (1, 'repeat')]
    assert len(fake.calls) == 3


def test_refused_occurrences_count_toward_total_without_fake_success(monkeypatch):
    fake = FakeSearch()
    execute, call, task, messages, events = invoke_task(
        monkeypatch, fake, {'queries': [
            {'query': 'ok'},
            {'query': '   '},
            17,
            {'query': 'ok2'},
        ]}, contracts=False)
    execute(0, call)

    frames = progress(events)
    assert len(frames) == 4
    assert all(event['batchTotal'] == 4 for event in frames)
    assert sorted(event['batchDone'] for event in frames) == [1, 2, 3, 4]
    refused = [event for event in frames
               if event['batchItem'] in {'item 2', 'item 3'}]
    assert len(refused) == 2 and all(event['batchOk'] is False for event in refused)
    assert all('invalid' in event['detail'] for event in refused)
    assert all(event['batchOk'] is True for event in frames
               if event not in refused)
    assert [query for query, *_ in fake.calls] == ['ok', 'ok2']
    done = next(event for event in events if event['type'] == 'tool_done')
    assert 'Search item 2' in done['toolContent']
    assert 'Search item 3' in done['toolContent']


def test_search_diagnostic_refuses_fake_success_but_no_matches_stays_ok(monkeypatch):
    fake = FakeSearch({
        ('network', ''): ([], {'reason': 'network_error'}, None, None),
        ('empty', ''): ([], {'reason': 'no_matches'}, None, None),
        ('partial', ''): ([], {'reason': 'no_matches',
                               'engine_errors': {'google': 'timeout'}},
                          None, None),
    })
    execute, call, task, messages, events = invoke_task(
        monkeypatch, fake, {'queries': [
            {'query': 'network', 'vertical': 'off'},
            {'query': 'empty', 'vertical': 'off'},
            {'query': 'partial', 'vertical': 'off'},
        ]})
    execute(0, call)

    outcomes = {event['batchItem']: event['batchOk']
                for event in progress(events)}
    assert outcomes == {'item 1': False, 'item 2': True, 'item 3': False}
    by_item = {event['batchItem']: event for event in progress(events)}
    assert 'failed' in by_item['item 1']['detail']
    assert 'failed' in by_item['item 3']['detail']
    assert 'network_error' not in json.dumps(progress(events))


def test_schema_rejected_batch_never_emits_progress_or_calls_backend(monkeypatch):
    fake = FakeSearch()
    execute, call, task, messages, events = invoke_task(
        monkeypatch, fake, {'queries': [
            {'query': 'valid'},
            {'query': 17},
        ]})
    execute(0, call)

    assert fake.calls == []
    assert progress(events) == []
    done = next(event for event in events if event['type'] == 'tool_done')
    assert done['status'] == 'rejected'
    assert done['contractError']
    assert task['tool_rounds'][0]['status'] == 'rejected'


def test_preset_stop_emits_no_success_frames_and_no_tool_done(monkeypatch):
    stop = threading.Event()
    stop.set()
    fake = FakeSearch()
    execute, call, task, messages, events = invoke_task(
        monkeypatch, fake, {'queries': [
            {'query': 'one'}, {'query': 'two'}, {'query': 'three'},
        ]}, abort=stop)
    assert execute(0, call) is None

    assert fake.calls == []
    frames = progress(events)
    assert len(frames) == 3
    assert all(event['batchOk'] is False for event in frames)
    assert all('cancelled' in event['detail'] for event in frames)
    assert not any(event['type'] == 'tool_done' for event in events)
    assert messages == []
    assert task['tool_rounds'][0]['status'] == 'searching'


def test_mid_batch_stop_marks_unstarted_items_without_calling_backend(monkeypatch):
    stop = threading.Event()
    first_started = threading.Event()

    def on_search(query):
        if query == 'alpha':
            first_started.set()
        elif query == 'beta':
            assert first_started.wait(10)
            stop.set()

    fake = FakeSearch(on_search=on_search)
    execute, call, task, messages, events = invoke_task(
        monkeypatch, fake, {'queries': [
            {'query': 'alpha'}, {'query': 'beta'}, {'query': 'gamma'},
        ]}, abort=stop)
    assert execute(0, call) is None

    assert 'gamma' not in [query for query, *_ in fake.calls]
    frames = progress(events)
    assert len(frames) == 3
    assert sorted(event['batchDone'] for event in frames) == [1, 2, 3]
    gamma = next(event for event in frames if event['batchItem'] == 'item 3')
    assert gamma['batchOk'] is False
    assert 'cancelled' in gamma['detail']
    assert not any(event['type'] == 'tool_done' for event in events)
    assert messages == []


def test_more_than_one_hundred_occurrences_are_all_reported(monkeypatch):
    fake = FakeSearch()
    queries = [{'query': f'q-{index}'} for index in range(101)]
    execute, call, task, messages, events = invoke_task(
        monkeypatch, fake, {'queries': queries})
    execute(0, call)

    frames = progress(events)
    assert len(frames) == 101
    assert all(event['batchTotal'] == 101 for event in frames)
    assert sorted(event['batchDone'] for event in frames) == list(range(1, 102))
    assert {event['batchItem'] for event in frames} == {
        f'item {index}' for index in range(1, 102)}
    last = next(event for event in frames if event['batchItem'] == 'item 101')
    assert 'item 101' in last['detail'] and 'ok' in last['detail']
    done = next(event for event in events if event['type'] == 'tool_done')
    assert len(done['results']) == 101
    assert len(fake.calls) == 101


def test_fetch_batch_emits_shared_progress_and_preserves_results(monkeypatch):
    fake = FakeFetch(fail={'https://example.test/b'})
    execute, call, task, messages, events = invoke_task(
        monkeypatch, fake, {'urls': [
            {'url': 'https://example.test/a'},
            {'url': 'https://example.test/b'},
        ]}, name='fetch_url')
    execute(0, call)

    frames = progress(events)
    assert len(frames) == 2
    assert all(event['batchTotal'] == 2 for event in frames)
    assert all(event['toolName'] == 'fetch_url' for event in frames)
    assert {event['batchItem']: event['batchOk'] for event in frames} == {
        'item 1': True,
        'item 2': False,
    }
    done = next(event for event in events if event['type'] == 'tool_done')
    assert len(done['results']) == 2
    assert 'content:https://example.test/a' in done['toolContent']
    assert 'Failed to fetch https://example.test/b' in done['toolContent']
    assert sorted(fake.calls) == [
        'https://example.test/a', 'https://example.test/b']


def test_fetch_invalid_occurrences_count_toward_total(monkeypatch):
    fake = FakeFetch()
    execute, call, task, messages, events = invoke_task(
        monkeypatch, fake, {'urls': [
            {'url': 'https://example.test/a'},
            {'url': '   '},
            {},
            'https://example.test/b',
        ]}, name='fetch_url', contracts=False)
    execute(0, call)

    frames = progress(events)
    assert len(frames) == 4
    assert all(event['batchTotal'] == 4 for event in frames)
    assert sorted(event['batchDone'] for event in frames) == [1, 2, 3, 4]
    invalid = [event for event in frames
               if event['batchItem'] in {'item 2', 'item 3'}]
    assert len(invalid) == 2
    assert all(event['batchOk'] is False for event in invalid)
    assert all('invalid' in event['detail'] for event in invalid)
    assert sorted(fake.calls) == [
        'https://example.test/a', 'https://example.test/b']


def test_research_adapter_uses_its_own_round_and_call_identity(monkeypatch):
    fake = FakeSearch()
    execute, call, messages, events = invoke_research(
        monkeypatch, fake, {'queries': [
            {'query': 'alpha'}, {'query': 'beta'},
        ]})
    execute(0, call)

    frames = progress(events)
    assert len(frames) == 2
    start = next(event for event in events if event['type'] == 'tool_start')
    done = next(event for event in events if event['type'] == 'tool_done')
    assert start['roundNum'] == done['roundNum'] == 1
    assert start['toolCallId'] == done['toolCallId'] == 'research-call'
    assert all(event['roundNum'] == 1 for event in frames)
    assert all(event['toolCallId'] == 'research-call' for event in frames)
    assert sorted(event['batchDone'] for event in frames) == [1, 2]


def test_old_progress_frames_without_batch_fields_remain_valid(monkeypatch):
    """A consumer of legacy frames must not require the new batch fields."""
    fake = FakeSearch()
    execute, call, task, messages, events = invoke_task(
        monkeypatch, fake, {'queries': [{'query': 'alpha'}]})
    execute(0, call)
    legacy = {'type': 'tool_progress', 'roundNum': 1, 'toolCallId': 'legacy',
              'detail': 'running'}
    # The shared event schema accepts a frame without batch fields.
    from lib.agent_core.events import require_registered_event
    require_registered_event(legacy)
    assert progress(events)


def test_two_owners_keep_independent_counters_and_call_identity(monkeypatch):
    fake = FakeSearch()
    monkeypatch.setattr(tools, 'load_paper_search_backend', fake.backend)
    _, documents = tools.freeze_paper_tool_epoch(
        tools.build_research_tool_schemas())
    shim = {'_toolContractDocumentsByName': documents}
    collected = {}

    def run(owner):
        task = {'round_counter': 0, 'tool_rounds': []}
        messages, events = [], []
        execute = tools.make_paper_task_tool_executor(
            task, messages, user_question=owner,
            abort_signal=threading.Event(), exec_shim=shim,
            result_budget=tools.PaperToolResultBudgetV2(),
            paper_tool_executor=tools.execute_paper_tool,
            on_tool_event=events.append, log_prefix=f'[Paper:{owner}]')
        execute(0, {'id': f'call-{owner}', 'function': {
            'name': 'web_search', 'arguments': json.dumps({'queries': [
                {'query': f'{owner}-1'}, {'query': f'{owner}-2'}]})}})
        collected[owner] = events

    threads = [threading.Thread(target=run, args=(owner,))
               for owner in ('a', 'b')]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join(10)
        assert not thread.is_alive()

    for owner in ('a', 'b'):
        frames = progress(collected[owner])
        assert len(frames) == 2
        assert all(event['toolCallId'] == f'call-{owner}' for event in frames)
        assert all(event['batchTotal'] == 2 for event in frames)
        assert sorted(event['batchDone'] for event in frames) == [1, 2]
        assert {event['batchItem'] for event in frames} == {
            'item 1', 'item 2'}


def test_handled_fetch_failure_is_not_reported_as_success(monkeypatch):
    fake = FakeFetch(handled={'https://example.test/handled'})
    execute, call, task, messages, events = invoke_task(
        monkeypatch, fake, {'urls': [
            {'url': 'https://example.test/ok'},
            {'url': 'https://example.test/handled'},
        ]}, name='fetch_url')
    execute(0, call)

    outcomes = {event['batchItem']: event['batchOk']
                for event in progress(events)}
    assert outcomes == {
        'item 1': True,
        'item 2': False,
    }
    done = next(event for event in events if event['type'] == 'tool_done')
    assert 'Failed to fetch https://example.test/handled' in done['toolContent']


def test_progress_sink_failure_never_fails_the_batch(monkeypatch):
    fake = FakeSearch()
    backend = fake.backend()

    def reject_progress(*_args, **_kwargs):
        raise RuntimeError('controlled progress sink failure')

    content, display, diag, engine, verticals = tools.execute_paper_tool(
        'web_search',
        json.dumps({'queries': [{'query': 'alpha'}, {'query': 'beta'}]}),
        search_backend=backend, on_batch_item=reject_progress)
    assert len(fake.calls) == 2
    assert [row['_q'] for row in display] == ['alpha', 'beta']
    assert 'alpha||auto' in content and 'beta||auto' in content


def test_retained_renderer_shows_the_folded_batch_contract():
    import os
    from tests._jsdom import JS_DIR, run_harness

    round_row = {
        'roundNum': 1, 'llmRound': 0, 'toolName': 'web_search',
        'query': '3 searches', 'toolCallId': 'batch-call',
        'status': 'searching', 'results': [
            {'title': 'alpha', '_q': 'alpha'},
            {'title': 'beta', '_q': 'beta'},
            {'title': 'gamma', '_q': 'gamma'},
        ],
        '_batchTotal': 3, '_batchDone': 3, '_batchFailed': 1,
    }
    body = r'''
const { setup } = require(process.env.JSDOM_HARNESS);
const { document, check, report } = setup({
  root: process.argv[3],
  html: '<!DOCTYPE html><body></body>',
  targets: [process.argv[2]],
});
const root = document.createElement('div');
root.innerHTML = renderToolRoundsHTML([__ROUND__], true);
const badge = root.querySelector('.ptool-batch-progress');
check('batch_counter_rendered', Boolean(badge)
  && badge.textContent.includes('3/3'));
const failed = root.querySelector('.ptool-batch-failed');
check('batch_failure_rendered', Boolean(failed)
  && failed.textContent.includes('1 failed'));
report();
'''.replace('__ROUND__', json.dumps(round_row))
    run_harness(
        target_js=os.path.join(JS_DIR, 'ui', 'tool_rounds.js'),
        body_js=body, expect_pass=2, label='paper batch retained renderer')


@pytest.fixture(params=['report', 'recommend'])
def paper_progress_lane(request, monkeypatch):
    """Bind both real event sinks to a disposable registry, not the service bus."""
    from lib.agent_core import push, task_abort_signal
    from lib.agent_core.task_runtime import TaskRuntime
    from lib.paper import recommend_runtime, report_runtime

    lane = request.param
    runtime = TaskRuntime(f'paper-{lane}', push_channel='paper')
    monkeypatch.setattr(task_abort_signal, 'ensure_watcher', lambda: None)
    if lane == 'report':
        monkeypatch.setattr(report_runtime, '_report_runtime', runtime)
        append = report_runtime._append_report_event
    else:
        monkeypatch.setattr(recommend_runtime, '_recommend_runtime', runtime)
        append = recommend_runtime._append_recommend_event

    pushed = []

    def capture(channel, task_id, event, *, user_id):
        pushed.append((channel, task_id, user_id, dict(event)))

    monkeypatch.setattr(push, 'push_event', capture)

    def bind(task, backend):
        monkeypatch.setattr(tools, 'load_paper_search_backend', backend.backend)
        _, documents = tools.freeze_paper_tool_epoch(tools.build_research_tool_schemas())
        messages = []
        kwargs = dict(user_question='synthetic context', abort_signal=task['abort_event'],
                      result_budget=tools.PaperToolResultBudgetV2(),
                      on_tool_event=lambda event: append(task, event),
                      paper_tool_executor=tools.execute_paper_tool)
        if lane == 'report':
            execute = tools.make_paper_task_tool_executor(
                task, messages, exec_shim={'_toolContractDocumentsByName': documents},
                log_prefix='synthetic', include_llm_round=True, **kwargs)
        else:
            execute = tools.make_research_tool_executor(
                messages, contract_documents_for_round=lambda _round: documents, **kwargs)
        return execute, messages

    return runtime, bind, pushed


def _new_progress_carrier(runtime, owner, task_id=None):
    task = runtime.create(task_id=task_id, user_id=owner)
    runtime.update_fields(task['id'], fields={
        'task_id': task['id'], 'round_counter': 0, 'tool_rounds': []})
    return task


def _synthetic_call(call_id, name, values):
    batch_key, item_key = ('queries', 'query') if name == 'web_search' else ('urls', 'url')
    args = {batch_key: [{item_key: value} for value in values]}
    return {'id': call_id, 'function': {'name': name, 'arguments': json.dumps(args)}}


@pytest.mark.parametrize('tool_name', ['web_search', 'fetch_url'])
def test_submit_failure_keeps_its_outcome_after_owned_stop(
        monkeypatch, paper_progress_lane, tool_name):
    from lib.observability import InstrumentedThreadPoolExecutor

    runtime, bind, pushed = paper_progress_lane
    task = _new_progress_carrier(runtime, 771)
    task_id = task['id']
    values = ['rejected-by-pool', 'ok', 'worker-failed', 'stop-skipped']
    if tool_name == 'web_search':
        backend = FakeSearch({(values[2], ''): RuntimeError('synthetic provider failure')})
    else:
        values = [f'https://example.invalid/{value}' for value in values]
        backend = FakeFetch(fail=[values[2]])
    execute, messages = bind(task, backend)
    real_submit = InstrumentedThreadPoolExecutor.submit
    submitted, entered = [], []

    def submit(pool, fn, *args, **kwargs):
        submitted.append(len(submitted) + 1)
        if submitted[-1] == 1:
            assert not task['abort_event'].is_set()
            raise RuntimeError('synthetic submission refusal')
        if submitted[-1] == 4:
            # Complete both genuinely admitted workers before Stop; the
            # shared collector has not consumed any receipts yet.
            entered[0].result(timeout=5)
            assert type(entered[1].exception(timeout=5)) is RuntimeError
            assert runtime.abort_owned(task_id, user_id=771, expected_task=task)
        future = real_submit(pool, fn, *args, **kwargs)
        entered.append(future)
        return future

    monkeypatch.setattr(InstrumentedThreadPoolExecutor, 'submit', submit)
    call_id = 'call-synthetic-id'
    execute(0, _synthetic_call(call_id, tool_name, values))

    assert submitted == [1, 2, 3, 4] and len(entered) == 3
    calls = [call[0] for call in backend.calls] if tool_name == 'web_search' else backend.calls
    assert sorted(calls) == sorted(values[1:3])
    events = runtime.poll(task_id, 0)['events']
    frames = progress(events)
    assert [event['batchDone'] for event in frames] == [1, 2, 3, 4]
    assert all(event['batchTotal'] == 4 and event['toolCallId'] == call_id
               and event['roundNum'] == 1 for event in frames)
    assert {event['batchItem']: (event['batchOk'], event['detail'].rsplit(' · ', 1)[1])
            for event in frames} == {
                'item 1': (False, 'failed'), 'item 2': (True, 'ok'),
                'item 3': (False, 'failed'), 'item 4': (False, 'cancelled')}
    assert frames == [event for _, tid, owner, event in pushed
                      if tid == task_id and owner == 771 and event['type'] == 'tool_progress']
    if tool_name == 'web_search':
        assert not messages and not any(event['type'] == 'tool_done' for event in events)


@pytest.mark.parametrize('pause_at', ['append_entry', 'event_lock', 'replay_write', 'push'])
def test_progress_publication_uses_the_registered_owner_and_generation(
        monkeypatch, paper_progress_lane, pause_at):
    from concurrent.futures import ThreadPoolExecutor

    from lib.agent_core import push

    runtime, bind, pushed = paper_progress_lane
    old = _new_progress_carrier(runtime, 771)
    task_id = old['id']
    fake = FakeSearch()
    execute, messages = bind(old, fake)
    original_append = runtime.append_event
    original_push = push.push_event
    original_lock = old['events_lock']
    paused, resume = threading.Event(), threading.Event()
    caller = threading.local()
    old_id = 'old-synthetic-call'

    def old_progress(event):
        return event.get('type') == 'tool_progress' and event.get('toolCallId') == old_id

    def wait_for_replacement():
        paused.set()
        assert resume.wait(10), 'synthetic replacement was not released'

    def append_event(tid, event, **kwargs):
        if not old_progress(event):
            return original_append(tid, event, **kwargs)
        if pause_at == 'append_entry':
            # The candidate's sink has already returned from get_owned here.
            wait_for_replacement()
        caller.appending = True
        try:
            return original_append(tid, event, **kwargs)
        finally:
            caller.appending = False

    class ObservedEventLock:
        def __enter__(self):
            if pause_at == 'event_lock' and getattr(caller, 'appending', False):
                # The candidate has also taken its own get() snapshot here.
                # Moving the ordinary lookup into append_event isn't enough.
                wait_for_replacement()
            return original_lock.__enter__()

        def __exit__(self, *error):
            return original_lock.__exit__(*error)

    class ObservedReplay(list):
        def append(self, event):
            if pause_at == 'replay_write' and old_progress(event):
                wait_for_replacement()
            return super().append(event)

    def capture(channel, tid, event, *, user_id):
        if pause_at == 'push' and old_progress(event):
            wait_for_replacement()
        return original_push(channel, tid, event, user_id=user_id)

    monkeypatch.setattr(runtime, 'append_event', append_event)
    monkeypatch.setitem(old, 'events_lock', ObservedEventLock())
    monkeypatch.setitem(old, 'events', ObservedReplay())
    monkeypatch.setattr(push, 'push_event', capture)

    with ThreadPoolExecutor(max_workers=1) as conductor:
        worker = conductor.submit(execute, 0, _synthetic_call(old_id, 'web_search', ['old query']))
        try:
            assert paused.wait(10), 'real producer failed to reach the publication boundary'
            if pause_at == 'replay_write':
                # At the actual list mutation, this other thread must not be
                # able to acquire the same lock that authorizes replacement.
                # An ordinary re-read, even just before mutation, fails this.
                could_replace = runtime._lock.acquire(blocking=False)
                if could_replace:
                    runtime._lock.release()
                assert not could_replace, 'registry is unguarded during replay mutation'
                resume.set()
                worker.result(timeout=10)
            assert runtime.get_owned(task_id, user_id=771) is old
            assert runtime.finish(task_id, expected_task=old, result='synthetic terminal')
            replacement = _new_progress_carrier(runtime, 772, task_id)
            assert runtime.get_owned(task_id, user_id=772) is replacement
        finally:
            resume.set()
        worker.result(timeout=10)

    assert fake.calls == [('old query', '', 'auto')]
    assert messages[-1]['tool_call_id'] == old_id  # publishing is not execution admission
    assert runtime.poll(task_id, 0)['events'] == []
    # An append accepted before replacement is not dropped: its delayed push
    # still belongs to owner 771. A post-replacement append is never accepted.
    old_pushed = [(channel, tid, owner, event) for channel, tid, owner, event in pushed
                  if old_progress(event)]
    if pause_at in {'push', 'replay_write'}:
        assert old_pushed == [('paper', task_id, 771, progress(old['events'])[0])]
    else:
        assert progress(old['events']) == []
        assert old_pushed == []

    new_execute, _ = bind(replacement, fake)
    new_execute(0, _synthetic_call('new-synthetic-call', 'web_search', ['new query']))
    new_frames = progress(runtime.poll(task_id, 0)['events'])
    assert [event['toolCallId'] for event in new_frames] == ['new-synthetic-call']
    assert [(tid, owner, event) for _, tid, owner, event in pushed
            if event.get('type') == 'tool_progress' and not old_progress(event)] == [
                (task_id, 772, new_frames[0])]
