"""Paper search batches traverse the real adapter, round events, and model feedback."""

import json
import threading

import pytest

from lib.paper import tools
from lib.tools.result_value import tool_result_failure_verdict

pytestmark = pytest.mark.unit


class FakeSearch:
    def __init__(self, *, fail=(), on_search=None):
        self.calls = []
        self.fail = set(fail)
        self.on_search = on_search
        self.lock = threading.Lock()

    def search(self, query, user_question, freshness, vertical='auto'):
        with self.lock:
            self.calls.append((query, user_question, freshness, vertical))
        if self.on_search:
            self.on_search(query)
        if (query, freshness) in self.fail:
            raise RuntimeError('controlled provider failure')
        return ([{'title': f'{query}|{freshness}|{vertical}'}], None, None, None)

    def backend(self):
        return tools.PaperSearchBackend(
            web_search_one=self.search,
            fetch_url_one=lambda *args, **kwargs: None,
            format_search_response=lambda results, **kwargs: results[0]['title'],
            format_search_display=lambda results: [dict(row) for row in results],
            format_fetch_display=lambda *args: {},
            vertical_header_for_llm=lambda result: '',
            vertical_to_sse_payload=lambda result: None,
        )


def invoke(monkeypatch, fake, queries, *, contracts=True, abort=None):
    """Use the same adapter, event projection and result budget as paper tasks."""
    monkeypatch.setattr(tools, 'load_paper_search_backend', fake.backend)
    shim = {}
    if contracts:
        schemas = tools.build_research_tool_schemas()
        _, documents = tools.freeze_paper_tool_epoch(schemas)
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
        'name': 'web_search', 'arguments': json.dumps({'queries': queries})}}
    return execute, call, task, messages, events


@pytest.mark.parametrize('count', [1, 5, 6, 8, 10])
def test_all_schema_valid_occurrences_reach_backend_and_feedback(monkeypatch, count):
    fake = FakeSearch()
    queries = [{'query': f'q-{i}', 'freshness': 'week', 'vertical': 'off'}
               for i in range(count)]
    execute, call, task, messages, events = invoke(monkeypatch, fake, queries)
    visible = execute(0, call)
    print(f'paper batch submitted={count}, backend_calls={len(fake.calls)}')
    assert len(fake.calls) == count
    assert sorted(fake.calls) == sorted(
        (f'q-{i}', 'paper context', 'week', 'off') for i in range(count))
    expected = [f'q-{i}|week|off' for i in range(count)]
    assert [r['title'] for r in task['tool_rounds'][0]['results']] == expected
    assert events[-1]['results'] == task['tool_rounds'][0]['results']
    assert events[-1]['status'] == 'done'
    assert messages[-1]['content'] == visible
    assert [visible.index(item) for item in expected] == sorted(
        visible.index(item) for item in expected)


def test_duplicate_empty_and_partial_failure_keep_occurrence_identity(monkeypatch):
    fake = FakeSearch(fail={('same', 'week')})
    queries = [
        {'query': 'same', 'freshness': 'day', 'vertical': 'off'},
        {'query': '  '},
        {'query': 'same', 'freshness': 'week', 'vertical': 'off'},
        {'query': 'last', 'freshness': 'month', 'vertical': 'off'},
    ]
    execute, call, task, messages, events = invoke(monkeypatch, fake, queries)
    content = execute(0, call)
    assert sorted((q, f) for q, _, f, _ in fake.calls) == [
        ('last', 'month'), ('same', 'day'), ('same', 'week')]
    rows = task['tool_rounds'][0]['results']
    assert [(row['_queryIndex'], row['_q'], row['title']) for row in rows] == [
        (0, 'same', 'same|day|off'), (3, 'last', 'last|month|off')]
    assert rows == events[-1]['results']
    assert 'same|week|off' not in content
    assert content.index('same|day|off') < content.index('Search item 2')
    assert content.index('Search item 2') < content.index('Search item 3')
    assert content.index('Search item 3') < content.index('last|month|off')
    assert 'invalid' in content.lower() and 'failed' in content.lower()
    assert messages[-1]['content'] == content


def test_out_of_order_completion_projects_in_original_order(monkeypatch):
    fake = FakeSearch()
    second_formatted = threading.Event()
    backend = fake.backend()
    original_search = backend.web_search_one

    def search(query, *args, **kwargs):
        if query == 'first':
            second_formatted.wait()  # pytest's test-level hang guard owns the deadline
        return original_search(query, *args, **kwargs)

    def display(results):
        if results[0]['title'].startswith('second|'):
            second_formatted.set()
        return [dict(row) for row in results]

    backend = tools.PaperSearchBackend(
        web_search_one=search, fetch_url_one=backend.fetch_url_one,
        format_search_response=backend.format_search_response,
        format_search_display=display, format_fetch_display=backend.format_fetch_display,
        vertical_header_for_llm=backend.vertical_header_for_llm,
        vertical_to_sse_payload=backend.vertical_to_sse_payload)
    monkeypatch.setattr(fake, 'backend', lambda: backend)
    execute, call, task, messages, events = invoke(
        monkeypatch, fake, [{'query': 'first'}, {'query': 'second'}])
    content = execute(0, call)
    assert [row['_q'] for row in events[-1]['results']] == ['first', 'second']
    assert content.index('first||auto') < content.index('second||auto')
    assert task['tool_rounds'][0]['results'] == events[-1]['results']
    assert messages[-1]['content'] == content


def test_duplicate_queries_are_both_executed_and_remain_separate(monkeypatch):
    fake = FakeSearch()
    queries = [
        {'query': 'repeat', 'freshness': 'day', 'vertical': 'off'},
        {'query': 'repeat', 'freshness': 'month', 'vertical': 'off'},
    ]
    execute, call, task, messages, events = invoke(monkeypatch, fake, queries)
    content = execute(0, call)
    assert sorted((q, f) for q, _, f, _ in fake.calls) == [
        ('repeat', 'day'), ('repeat', 'month')]
    rows = events[-1]['results']
    assert [(r['_queryIndex'], r['title']) for r in rows] == [
        (0, 'repeat|day|off'), (1, 'repeat|month|off')]
    assert content.index('Search item 1') < content.index('repeat|day|off')
    assert content.index('repeat|day|off') < content.index('Search item 2')
    assert content.index('Search item 2') < content.index('repeat|month|off')
    assert task['tool_rounds'][0]['results'] == rows
    assert messages[-1]['content'] == content


def test_legacy_invalid_entries_are_reported_without_losing_valid_siblings(monkeypatch):
    fake = FakeSearch()
    queries = [{'query': None}, 17, {}, {'query': 'valid'}]
    execute, call, task, _, events = invoke(monkeypatch, fake, queries, contracts=False)
    content = execute(0, call)
    assert [q for q, *_ in fake.calls] == ['valid']
    assert [r['_queryIndex'] for r in task['tool_rounds'][0]['results']] == [3]
    assert all(f'Search item {i}' in content for i in (1, 2, 3))
    assert content.index('Search item 3') < content.index('valid||auto')
    assert events[-1]['status'] == 'done'


def test_all_failed_or_invalid_searches_have_error_identity():
    fake = FakeSearch(fail={('bad', ''), ('worse', '')})
    content, display, _, _, _ = tools.execute_paper_tool(
        'web_search', json.dumps({'queries': [
            {'query': 'bad'}, {'query': ' '}, {'query': 'worse'}]}),
        search_backend=fake.backend())
    assert tool_result_failure_verdict(content) == 'error'
    assert display == []
    assert all(f'Search item {i}' in content for i in (1, 2, 3))
    assert 'failed' in content and 'invalid' in content


def test_successful_search_with_zero_matches_is_not_a_provider_failure():
    base = FakeSearch().backend()
    backend = tools.PaperSearchBackend(
        web_search_one=lambda *args, **kwargs: ([], {'reason': 'no_matches'}, None, None),
        fetch_url_one=base.fetch_url_one,
        format_search_response=lambda *args, **kwargs: 'No matches found.',
        format_search_display=lambda results: [],
        format_fetch_display=base.format_fetch_display,
        vertical_header_for_llm=base.vertical_header_for_llm,
        vertical_to_sse_payload=base.vertical_to_sse_payload)
    content, display, diag, _, _ = tools.execute_paper_tool(
        'web_search', '{"query":"no matches"}', search_backend=backend)
    assert tool_result_failure_verdict(content) is None
    assert content == 'No matches found.' and display == []
    assert diag == {'reason': 'no_matches'}


def test_schema_invalid_batch_is_rejected_before_any_backend_call(monkeypatch):
    fake = FakeSearch()
    execute, call, task, messages, events = invoke(
        monkeypatch, fake, [{'query': 'valid'}, {'query': 17}])
    content = execute(0, call)
    assert fake.calls == []
    assert 'NOT executed' in content
    assert 'queries' in content and '1' in content
    assert task['tool_rounds'][0]['status'] == events[-1]['status'] == 'rejected'
    assert messages[-1]['content'] == content


@pytest.mark.parametrize('cancel_before', [True, False])
def test_cancelled_batch_never_publishes_a_done_round_or_feedback(monkeypatch, cancel_before):
    stop = threading.Event()
    if cancel_before:
        stop.set()
    fake = FakeSearch(on_search=lambda _query: stop.set())
    execute, call, task, messages, events = invoke(
        monkeypatch, fake, [{'query': 'first'}, {'query': 'second'}], abort=stop)
    assert execute(0, call) is None
    types = [event['type'] for event in events]
    assert types[0] == 'tool_start'
    assert 'tool_done' not in types
    assert all(kind == 'tool_progress' for kind in types[1:])
    frames = [event for event in events if event['type'] == 'tool_progress']
    assert len(frames) == 2
    assert all(event['batchTotal'] == 2 for event in frames)
    assert sorted(event['batchDone'] for event in frames) == [1, 2]
    assert task['tool_rounds'][0]['status'] == 'searching'
    assert messages == []
    if cancel_before:
        assert fake.calls == []
        assert all(event['batchOk'] is False for event in frames)
        assert all('cancelled' in event['detail'] for event in frames)


def test_direct_cancelled_search_retains_typed_abort_identity():
    fake = FakeSearch()
    content, display, _, _, _ = tools.execute_paper_tool(
        'web_search', json.dumps({'queries': [{'query': 'one'}, {'query': 'two'}]}),
        abort=lambda: True, search_backend=fake.backend())
    assert tool_result_failure_verdict(content) == 'aborted'
    assert 'cancel' in content.lower()
    assert fake.calls == [] and display == []


def test_research_adapter_cancellation_leaves_settlement_to_loop(monkeypatch):
    from lib.agent_loop.agent_loop import AbortSignal

    stop = threading.Event()
    fake = FakeSearch(on_search=lambda _query: stop.set())
    monkeypatch.setattr(tools, 'load_paper_search_backend', fake.backend)
    messages, events = [], []
    execute = tools.make_research_tool_executor(
        messages, user_question='paper context',
        abort_signal=AbortSignal.from_event(stop),
        result_budget=tools.PaperToolResultBudgetV2(),
        on_tool_event=events.append)
    assert execute(0, {'id': 'research-stop', 'function': {
        'name': 'web_search', 'arguments': '{"query":"probe"}'}}) is None
    assert fake.calls and stop.is_set()
    types = [event['type'] for event in events]
    assert types[0] == 'tool_start' and 'tool_done' not in types
    frames = [event for event in events if event['type'] == 'tool_progress']
    assert len(frames) == 1
    assert frames[0]['batchTotal'] == 1 and frames[0]['batchOk'] is True
    assert messages == []


def test_qa_search_stop_uses_existing_aborted_settlement(monkeypatch):
    import uuid
    import lib.paper.qa_engine as qa
    from lib.paper.qa_runtime import _new_qa_task

    task = _new_qa_task(
        'paper-search-stop-' + uuid.uuid4().hex, 'paper-' + uuid.uuid4().hex,
        'en', 'kimi-k3', question='declared question', user_id=1,
        config={'tools': {'schemaBudgetTokens': 0}})
    fake = FakeSearch(on_search=lambda _query: task['abort_event'].set())
    monkeypatch.setattr(tools, 'load_paper_search_backend', fake.backend)
    requests = []

    def dispatch(history, on_content, **kwargs):
        requests.append(list(history))
        assert len(requests) == 1
        on_content('withdrawn draft')
        return ({'role': 'assistant', 'content': 'withdrawn draft', 'tool_calls': [
            {'id': 'search-stop', 'function': {
                'name': 'web_search', 'arguments': '{"query":"probe"}'}}]},
            'tool_calls', {})

    monkeypatch.setattr(qa, 'dispatch_stream', dispatch)
    messages = [{'role': 'system', 'content': 'context'},
                {'role': 'user', 'content': 'question'}]
    qa._run_qa_task(task, messages)
    assert fake.calls
    assert task['status'] == 'aborted', task.get('error')
    assert task['full_text'] == ''
    assert not any(message.get('role') == 'tool' for message in messages)
    assert not any(event.get('type') == 'tool_done' for event in task['events'])


def test_paper_round_results_render_after_real_adapter(monkeypatch):
    """Two eight-occurrence batches cross the real schema, adapter and UI."""
    import os
    from pathlib import Path
    from tests._jsdom import JS_DIR, ROOT, run_harness
    from tests._runtime_sections import native_module_path

    distinct = [{'query': f'paper-query-{i}'} for i in range(8)]
    repeated = list(distinct)
    repeated[1] = {'query': 'repeat', 'freshness': 'day'}
    repeated[6] = {'query': 'repeat', 'freshness': 'month'}
    rows = []
    for queries in (distinct, repeated):
        fake = FakeSearch()
        execute, call, task, messages, events = invoke(monkeypatch, fake, queries)
        visible = execute(0, call)
        row = task['tool_rounds'][0]
        assert len(fake.calls) == 8 and row['results'] == events[-1]['results']
        assert [result['_queryIndex'] for result in row['results']] == list(range(8))
        assert messages[-1]['content'] == visible
        assert all(f'Search item {i}' in visible for i in range(1, 9))
        rows.append(row)
    registry = native_module_path(
        '.native/paper-search-action-registry.js',
        Path(ROOT) / 'frontend/src/action-registry.ts')
    body = r'''
const fs = require('fs');
const path = require('path');
const { setup } = require(process.env.JSDOM_HARNESS);
const { window, document, check, report } = setup({
  root: process.argv[3],
  html: '<!DOCTYPE html><body><div id="chatInner"></div></body>',
  targets: [process.argv[4], process.argv[2], process.argv[5]],
  globals: { _convRenderFingerprint: () => 0, conversations: [], activeConvId: null },
});
const style = document.createElement('style');
style.textContent = fs.readFileSync(path.join(process.argv[3],
  'frontend/src/styles/application/08-tool-search-results.css'), 'utf8');
document.head.appendChild(style);
const dispose = installActionRegistry(() => undefined);
for (const [kind, round] of Object.entries(ROUNDS_PLACEHOLDER)) {
  const container = document.createElement('div');
  container.innerHTML = renderToolRoundsHTML([round], false);
  document.body.appendChild(container);
  const panel = container.querySelector('.ptool-panel');
  const block = container.querySelector('.ptool-results-block');
  const header = block.querySelector('.ptool-results-header');
  const content = block.querySelector('.ptool-results-content');
  const titles = [...content.querySelectorAll('.search-result-title')]
    .map((el) => el.textContent);
  check(kind + '-panel-open', !panel.classList.contains('collapsed'));
  check(kind + '-initially-folded', header.getAttribute('aria-expanded') === 'false'
    && /^0(?:px)?$/.test(window.getComputedStyle(content).maxHeight)
    && window.getComputedStyle(content).overflow === 'hidden');
  check(kind + '-eight-dom-rows', titles.length === 8);
  header.click();
  check(kind + '-click-expands', header.getAttribute('aria-expanded') === 'true'
    && block.classList.contains('expanded')
    && window.getComputedStyle(content).maxHeight === 'none');
  check(kind + '-last-result-reachable', titles.some((title) =>
    title.includes('paper-query-7||auto')));
  if (kind === 'distinct') {
    check('distinct-ordered', titles.every((title, i) =>
      title.includes('paper-query-' + i + '||auto')));
  } else {
    check('repeat-both-results-reachable', titles.some((title) => title.includes('repeat|day|auto'))
      && titles.some((title) => title.includes('repeat|month|auto')));
  }
  console.log(`PAPER_DOM ${kind} default=0 expanded=${titles.length} groups=${content.querySelectorAll('.search-query-group').length}`);
  container.remove();
}
dispose();
report();
'''.replace('ROUNDS_PLACEHOLDER', json.dumps({'distinct': rows[0], 'duplicate': rows[1]}))
    output = run_harness(
        target_js=os.path.join(JS_DIR, 'ui', 'tool_rounds.js'), body_js=body,
        extra_targets=[os.path.join(JS_DIR, 'ui', 'streaming_swarm_panel.js'), registry],
        expect_pass=12, label='paper adapter search batch presenter')
    print('\n'.join(line for line in output.splitlines() if line.startswith('PAPER_DOM ')))
