"""Model-facing streamed search occurrences retain failures and admission.

The model callback, real parser, pipeline, search handler, hook registry and
result formatting are exercised; only the search provider and event/audit
sinks are replaced. No model, network, storage, or production server is used.
"""
from __future__ import annotations

from collections import Counter
import json
import threading
from types import SimpleNamespace

import pytest

from lib.identity import PrincipalContext
from lib.tasks_pkg.handlers.search import _core, _handlers
from lib.tasks_pkg.streaming_tool_executor import StreamingToolAccumulator
from lib.tasks_pkg.tool_dispatch.api import execute_tool_pipeline, parse_tool_calls
from lib.tools.contracts import compile_execution_contract_documents
from lib.tools.search import build_search_tool

pytestmark = pytest.mark.unit


class SearchResults(list):
    """List with the same diagnostic sidecar as the search provider."""


class FakeSearch:
    def __init__(self, outcomes):
        self.outcomes = outcomes
        self.calls = []
        self.lock = threading.Lock()

    def __call__(self, query, **_kwargs):
        with self.lock:
            ordinal = sum(name == query for name, _ in self.calls) + 1
            sequence = self.outcomes.get(query, ['success'])
            outcome = sequence[min(ordinal - 1, len(sequence) - 1)]
            self.calls.append((query, outcome))
        if outcome == 'exception':
            raise RuntimeError(f'provider exception {query} #{ordinal}')
        if outcome == 'success':
            return SearchResults([{
                'title': f'RECOVERED {query} #{ordinal}',
                'url': f'https://example.invalid/{query}/{ordinal}',
                'source': 'fake',
                'snippet': f'evidence {query} #{ordinal}',
            }])
        results = SearchResults()
        results._search_diag = {
            'reason': 'no_matches' if outcome == 'empty' else 'partial_network_error',
            'reason_detail': f'{outcome} {query} #{ordinal}',
            'engine_errors': {} if outcome == 'empty' else {'fake': 'unavailable'},
            'engine_empty': ['fake'] if outcome == 'empty' else [],
            'engine_ok': ['fake'] if outcome == 'empty' else [],
        }
        return results


@pytest.fixture
def harness(monkeypatch):
    """Give every test its own task, event sinks, hooks, and fake provider."""
    from lib.tasks_pkg import tool_hooks

    events, audits = [], []
    def emit(_task, event, *_args, **_kwargs):
        events.append(dict(event))

    for path in (
        'lib.tasks_pkg.manager.append_event',
        'lib.tasks_pkg.executor._finalize.append_event',
        'lib.tasks_pkg.tool_dispatch._pipeline.append_event',
        'lib.tasks_pkg.tool_dispatch._parse.append_event',
        'lib.tasks_pkg.tool_dispatch._heartbeat.append_event',
        'lib.tasks_pkg.handlers.search._handlers.append_event',
    ):
        monkeypatch.setattr(path, emit)
    monkeypatch.setattr('lib.tasks_pkg.tool_call_outcome.audit_log',
                        lambda event, **fields: audits.append((event, fields)))
    monkeypatch.setattr(tool_hooks, '_pre_hooks', [])
    monkeypatch.setattr(tool_hooks, '_post_hooks', [])
    # All fixture text is synthetic. Do not consult the host vault or model
    # routing repository for credentials while settling it.
    monkeypatch.setattr('lib.tool_results.credential_redaction.known_credential_redactor',
                        lambda **_kwargs: None)
    monkeypatch.setattr(_core, 'resolve_vertical', lambda *_args: None)

    def make(outcomes, *, owner=1):
        backend = FakeSearch(outcomes)
        monkeypatch.setattr(_core, 'perform_web_search', backend)
        documents = compile_execution_contract_documents([build_search_tool()])
        task = {
            'id': 'search-prefetch-regression', 'convId': 'search-regression-conversation',
            '_userId': owner, '_coordinatorConversationPath': '',
            '_principalContext': PrincipalContext.user(
                subject_id=f'user:{owner}', owner_user_id=owner).to_payload(),
            'status': 'running', 'aborted': False, 'model': 'fixture',
            'events': [], 'events_lock': threading.Lock(), '_attended': False,
            'toolRounds': [], 'lastUserQuery': 'verify a search',
            'config': {'autoApply': True, 'tools': {'resultEnvelope': 'legacy'}},
            '_tool_env': SimpleNamespace(resolve=lambda name: (
                _handlers._handle_web_search if name == 'web_search' else None)),
            '_toolContractDocumentsByName': documents,
        }
        return task, backend

    return make


def search_arguments(batch):
    if batch:
        return {'queries': [{'query': 'alpha'}, {'query': 'beta'}], 'vertical': 'off'}
    return {'query': 'alpha', 'vertical': 'off'}


def occurrence(task, args, number, *, stream, before_dispatch=None,
               duplicate_callback=False, require_prefetch=True):
    """A provider call enters the actual streaming callback, parser and pipeline."""
    call = {'id': f'search-{number}', 'type': 'function', 'function': {
        'name': 'web_search', 'arguments': json.dumps(args)}}
    assistant = {'role': 'assistant', 'content': '', 'tool_calls': [call]}
    accumulator = None
    try:
        if stream:
            accumulator = StreamingToolAccumulator(
                task, project_path=None, tool_round_num=len(task['toolRounds']), round_num=number)
            accumulator.on_tool_call_ready(call)
            if duplicate_callback:
                accumulator.on_tool_call_ready(call)
            if require_prefetch:
                assert accumulator.submitted_count == 1
            accumulator.reconcile_announced_rounds(assistant)
            accumulator.inject_into_cache(task)
        if before_dispatch is not None:
            before_dispatch()
        parsed, _ = parse_tool_calls(
            assistant, task, round_num=number,
            tool_round_num=accumulator.tool_round_num if accumulator else len(task['toolRounds']),
            project_enabled=False,
            early_announced=accumulator.announced_tc_map if accumulator else {})
        assert len(parsed) == 1 and parsed[0][6] is None, parsed
        messages, settled = [assistant], []
        execute_tool_pipeline(
            task, parsed, cfg=task['config'], project_path=None,
            project_enabled=False, tool_list=[], messages=messages,
            all_search_results_text=[], round_num=number, model='fixture',
            internal_result_sink=SimpleNamespace(
                capture=lambda call_id, value: settled.append((call_id, value))))
        assert len(settled) == 1
        tool_messages = [message for message in messages if message.get('role') == 'tool']
        assert len(tool_messages) == 1 and tool_messages[0]['tool_call_id'] == call['id']
        return parsed[0][5], str(tool_messages[0]['content']), settled[0][1]
    finally:
        if accumulator is not None:
            accumulator.close(wait=True)


def diagnostic_reasons(row):
    """Accept both the primary diagnostic and per-query batch diagnostics."""
    values = row.get('searchDiags') or [row.get('searchDiag') or {}]
    flattened = []
    for value in values:
        flattened.extend(value.get('batch', [value]))
    return {value.get('reason') for value in flattened}


@pytest.mark.parametrize('batch', [False, True], ids=['single', 'batch'])
@pytest.mark.parametrize('outcome', ['empty', 'error', 'exception'])
def test_one_streamed_occurrence_reads_each_query_once(harness, batch, outcome):
    queries = ['alpha', 'beta'] if batch else ['alpha']
    task, backend = harness({q: [outcome] for q in queries})
    before_dispatch = []
    row, text, _ = occurrence(
        task, search_arguments(batch), 0, stream=True, duplicate_callback=True,
        before_dispatch=lambda: before_dispatch.append(Counter(q for q, _ in backend.calls)))
    assert before_dispatch == [Counter(queries)]
    assert Counter(q for q, _ in backend.calls) == Counter(queries)
    assert row['results'] == [] and 'RECOVERED' not in text
    reason = {'empty': 'no_matches', 'error': 'partial_network_error',
              'exception': 'exception'}[outcome]
    assert reason in diagnostic_reasons(row)


@pytest.mark.parametrize('batch', [False, True], ids=['single', 'batch'])
@pytest.mark.parametrize('outcome', ['empty', 'error', 'exception'])
@pytest.mark.parametrize('next_stream', [False, True], ids=['then-serial', 'then-stream'])
def test_failed_streamed_search_belongs_only_to_its_occurrence(
        harness, batch, outcome, next_stream):
    queries = ['alpha', 'beta'] if batch else ['alpha']
    # The second stream has a different diagnostic; it must not adopt the
    # first stream's result, and the subsequent serial occurrence recovers.
    attempts = 2 if next_stream else 1
    second_outcome = 'error' if outcome == 'empty' else 'empty'
    sequence = [outcome] + ([second_outcome] if next_stream else []) + ['success']
    task, backend = harness({q: sequence for q in queries})
    args = search_arguments(batch)

    before_dispatch = []
    first, first_text, _ = occurrence(
        task, args, 0, stream=True, duplicate_callback=True,
        before_dispatch=lambda: before_dispatch.append(Counter(q for q, _ in backend.calls)))
    assert before_dispatch == [Counter(queries)], 'the real callback did not prefetch each query'
    assert Counter(q for q, _ in backend.calls) == Counter(queries), (
        'one completed prefetch must not be repeated by callback or formal dispatch')
    assert first['results'] == [] and 'RECOVERED' not in first_text
    expected_reason = {'empty': 'no_matches', 'error': 'partial_network_error',
                       'exception': 'exception'}[outcome]
    assert expected_reason in diagnostic_reasons(first)

    if next_stream:
        second, second_text, _ = occurrence(task, args, 1, stream=True)
        assert Counter(q for q, _ in backend.calls) == Counter({q: 2 for q in queries})
        assert second['results'] == [] and 'RECOVERED' not in second_text
        second_reason = 'partial_network_error' if second_outcome == 'error' else 'no_matches'
        assert second_reason in diagnostic_reasons(second)

    recovered, text, _ = occurrence(task, args, attempts, stream=False)
    assert Counter(q for q, _ in backend.calls) == Counter({q: attempts + 1 for q in queries}), (
        'a later occurrence must not reuse an earlier empty or failed search')
    for query in queries:
        assert f'RECOVERED {query}' in text
    assert len(recovered['results']) == len(queries)


@pytest.mark.parametrize('next_stream', [False, True], ids=['then-serial', 'then-stream'])
def test_partial_batch_failure_cannot_mask_recovery(harness, next_stream):
    task, backend = harness({'alpha': ['success'], 'beta': ['error', 'success']})
    args = search_arguments(True)
    first, text, _ = occurrence(task, args, 0, stream=True)
    assert Counter(q for q, _ in backend.calls) == Counter(['alpha', 'beta'])
    assert 'RECOVERED alpha' in text and 'RECOVERED beta' not in text
    assert len(first['results']) == 1

    recovered, text, _ = occurrence(task, args, 1, stream=next_stream)
    assert Counter(q for q, _ in backend.calls)['beta'] == 2
    assert 'RECOVERED alpha' in text and 'RECOVERED beta' in text
    assert len(recovered['results']) == 2


@pytest.mark.parametrize('stream', [False, True], ids=['serial-control', 'streamed'])
@pytest.mark.parametrize('batch', [False, True], ids=['single', 'batch'])
def test_pre_hook_refusal_prevents_search_and_cached_delivery(harness, monkeypatch, stream, batch):
    from lib.tasks_pkg import tool_hooks

    task, backend = harness({})
    seen = []
    def block(name, args, _task):
        seen.append((name, dict(args)))
        return tool_hooks.HookResult('block', 'fixture forbids this search')
    monkeypatch.setattr(tool_hooks, '_pre_hooks', [block])

    before_dispatch = []
    row, content, settled = occurrence(
        task, search_arguments(batch), 0, stream=stream, require_prefetch=False,
        before_dispatch=lambda: before_dispatch.append(list(backend.calls)))
    # A rejecting safety hook must run exactly once, before the speculative
    # provider sees the request, not merely hide an already-executed result.
    assert (len(seen), before_dispatch) == (1, [[]]), (
        'the pre-hook was bypassed or a rejected query reached the provider')
    assert row['status'] == 'rejected' and settled.execution_status != 'ok'
    assert 'fixture forbids this search' in content and 'RECOVERED' not in content
    assert backend.calls == [], 'a blocked query must never reach the provider'


@pytest.mark.parametrize('stream', [False, True], ids=['serial-control', 'streamed'])
@pytest.mark.parametrize('batch', [False, True], ids=['single', 'batch'])
def test_pre_hook_rewrite_uses_modified_arguments(harness, monkeypatch, stream, batch):
    from lib.tasks_pkg import tool_hooks

    task, backend = harness({})
    seen = []
    rewritten = ({'queries': [{'query': 'rewritten-a'}, {'query': 'rewritten-b'}], 'vertical': 'off'}
                 if batch else {'query': 'rewritten-a', 'vertical': 'off'})
    def modify(name, args, _task):
        seen.append((name, dict(args)))
        return tool_hooks.HookResult('modify', modified_args=rewritten)
    monkeypatch.setattr(tool_hooks, '_pre_hooks', [modify])

    before_dispatch = []
    row, content, settled = occurrence(
        task, search_arguments(batch), 0, stream=stream, require_prefetch=False,
        before_dispatch=lambda: before_dispatch.append(list(backend.calls)))
    expected = ['rewritten-a', 'rewritten-b'] if batch else ['rewritten-a']
    original = {'alpha', 'beta'} if batch else {'alpha'}
    disclosed = [q for q, _ in before_dispatch[0] if q in original]
    assert (len(seen), disclosed) == (1, []), (
        'the pre-hook was bypassed or the original query reached the provider')
    counts = Counter(q for q, _ in backend.calls)
    assert counts == Counter(expected)
    assert row['status'] == 'done' and settled.execution_status == 'ok'
    assert all(f'RECOVERED {query}' in content for query in expected)
    assert 'RECOVERED alpha' not in content and 'RECOVERED beta' not in content


@pytest.mark.parametrize('batch', [False, True], ids=['single', 'batch'])
def test_prefetch_cannot_cross_owner_rebinding(harness, batch):
    task, backend = harness({})
    args = search_arguments(batch)
    queries = ['alpha', 'beta'] if batch else ['alpha']

    def rebind_owner():
        task['_userId'] = 2
        task['_principalContext'] = PrincipalContext.user(
            subject_id='user:2', owner_user_id=2).to_payload()

    row, content, _ = occurrence(task, args, 0, stream=True, before_dispatch=rebind_owner)
    assert Counter(q for q, _ in backend.calls) == Counter({q: 2 for q in queries}), (
        'owner 2 must not consume owner 1\'s speculative observation')
    assert row['status'] == 'done'
    for query in queries:
        assert f'RECOVERED {query} #2' in content
        assert f'RECOVERED {query} #1' not in content
