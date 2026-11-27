"""Batch progress frames carry only a safe original ordinal and a closed status.

The retained counter needs ``batchDone`` / ``batchTotal`` / ``batchOk`` and an
ordinal that keeps duplicate inputs distinguishable. It does NOT need the raw
query or URL: the candidate producer copied synthetic OAuth codes/states,
fragments, URL userinfo and ordinary q fields into ``tool_progress.batchItem``
and ``detail``, adding a second raw copy on success, failure and pre-Stop.

These tests drive the real Paper task/research adapters and the real
``execute_paper_tool`` with a synthetic no-network provider. They assert the
progress surface contains no synthetic label, while the provider still receives
the original execution arguments (redaction must not change what is searched).
The older ``tool_start`` / final-result exposure is intentionally NOT asserted
away: this change only stops the NEW per-item copies.
"""

from __future__ import annotations

import json
import threading

import pytest

from lib.agent_loop.agent_loop import AbortSignal
from lib.paper import tools

pytestmark = pytest.mark.unit

SECRET_CODE = 'SYNTHETIC_OAUTH_CODE_7f3c'
SECRET_STATE = 'SYNTHETIC_OAUTH_STATE_91ab'
SECRET_FRAGMENT = 'SYNTHETIC_FRAGMENT_access_token_5d2e'
SECRET_USERINFO = 'synthetic_user:synthetic_password'
SECRET_Q = 'SYNTHETIC_Q_FIELD_VALUE'
SECRET_URL = (f'https://{SECRET_USERINFO}@example.test/callback'
              f'?code={SECRET_CODE}&state={SECRET_STATE}#{SECRET_FRAGMENT}')
SECRET_QUERY = f'q={SECRET_Q}&code={SECRET_CODE}&state={SECRET_STATE}'
ALL_SECRETS = (SECRET_CODE, SECRET_STATE, SECRET_FRAGMENT,
               SECRET_USERINFO, SECRET_Q)


class SecretSearch:
    def __init__(self, *, fail=(), outcomes=None):
        self.calls = []
        self.fail = set(fail)
        self.outcomes = dict(outcomes or {})
        self.lock = threading.Lock()

    def search(self, query, user_question, freshness, vertical='auto'):
        with self.lock:
            self.calls.append(query)
        if query in self.fail:
            raise RuntimeError('synthetic provider failure')
        if query in self.outcomes:
            return self.outcomes[query]
        return ([{'title': 'synthetic result'}], None, None, None)

    def backend(self):
        return tools.PaperSearchBackend(
            web_search_one=self.search,
            fetch_url_one=lambda *args, **kwargs: None,
            format_search_response=lambda *args, **kwargs: 'synthetic formatted',
            format_search_display=lambda results: [dict(row) for row in results],
            format_fetch_display=lambda *args: {},
            vertical_header_for_llm=lambda result: '',
            vertical_to_sse_payload=lambda result: None,
        )


class SecretFetch:
    def __init__(self, *, fail=()):
        self.calls = []
        self.fail = set(fail)
        self.lock = threading.Lock()

    def fetch(self, url, user_question, fetch_reason=''):
        with self.lock:
            self.calls.append(url)
        if url in self.fail:
            raise RuntimeError('synthetic fetch failure')
        return {
            'url': url, 'page_content': 'synthetic body', 'is_pdf': False,
            'raw_chars': 14, 'filtered_chars': 14, 'error_msg': None,
        }

    def backend(self):
        return tools.PaperSearchBackend(
            web_search_one=lambda *args, **kwargs: None,
            fetch_url_one=self.fetch,
            format_search_response=lambda *args, **kwargs: '',
            format_search_display=lambda results: [],
            format_fetch_display=lambda item, short: {'url': item['url']},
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
        task, messages, user_question='synthetic context',
        abort_signal=abort or threading.Event(), exec_shim=shim,
        result_budget=tools.PaperToolResultBudgetV2(),
        paper_tool_executor=tools.execute_paper_tool,
        on_tool_event=events.append, log_prefix='[Paper:Privacy]',
    )
    call = {'id': 'privacy-call', 'function': {
        'name': name, 'arguments': json.dumps(args)}}
    return execute, call, task, messages, events


def invoke_research(monkeypatch, backend, args, *, name='web_search'):
    monkeypatch.setattr(tools, 'load_paper_search_backend', backend.backend)
    messages, events = [], []
    execute = tools.make_research_tool_executor(
        messages, user_question='synthetic context',
        abort_signal=AbortSignal.never(),
        result_budget=tools.PaperToolResultBudgetV2(),
        on_tool_event=events.append, log_prefix='[Paper:Privacy]',
    )
    call = {'id': 'privacy-research-call', 'function': {
        'name': name, 'arguments': json.dumps(args)}}
    return execute, call, messages, events


def progress(events):
    return [event for event in events if event.get('type') == 'tool_progress']


def assert_label_free(event):
    import re
    rendered = json.dumps(event, ensure_ascii=False)
    for secret in ALL_SECRETS:
        assert secret not in rendered, rendered
    item = event['batchItem']
    assert re.fullmatch(r'item \d+', item), event
    detail = event['detail']
    assert re.fullmatch(
        rf"{event['batchDone']}/{event['batchTotal']} · item \d+"
        rf"(?: · (?:ok|failed|invalid|cancelled))?", detail), event
    assert item in detail
    assert 'http' not in detail.lower()
    assert 'oauth' not in detail.lower()
    assert 'token' not in detail.lower()


def test_search_progress_never_copies_synthetic_labels(monkeypatch):
    fake = SecretSearch(fail={SECRET_QUERY})
    execute, call, task, messages, events = invoke_task(
        monkeypatch, fake, {'queries': [
            {'query': SECRET_URL}, {'query': SECRET_QUERY},
            {'query': SECRET_URL},
        ]})
    execute(0, call)

    frames = progress(events)
    assert len(frames) == 3
    assert all(event['batchTotal'] == 3 for event in frames)
    assert sorted(event['batchDone'] for event in frames) == [1, 2, 3]
    assert {event['batchOk'] for event in frames} == {True, False}
    assert {event['batchItem'] for event in frames} == {
        'item 1', 'item 2', 'item 3'}
    for event in frames:
        assert_label_free(event)
    assert sorted(fake.calls) == sorted(
        [SECRET_URL, SECRET_QUERY, SECRET_URL])
    assert messages[-1]['content']


def test_fetch_progress_never_copies_synthetic_labels(monkeypatch):
    fake = SecretFetch(fail={SECRET_URL})
    execute, call, task, messages, events = invoke_task(
        monkeypatch, fake, {'urls': [
            {'url': SECRET_URL}, {'url': f'https://example.test/?q={SECRET_Q}'},
            {'url': SECRET_URL},
        ]}, name='fetch_url')
    execute(0, call)

    frames = progress(events)
    assert len(frames) == 3
    assert all(event['toolName'] == 'fetch_url' for event in frames)
    assert sorted(event['batchDone'] for event in frames) == [1, 2, 3]
    assert {event['batchOk'] for event in frames} == {True, False}
    for event in frames:
        assert_label_free(event)
    assert sorted(fake.calls) == sorted([
        SECRET_URL, f'https://example.test/?q={SECRET_Q}', SECRET_URL])


def test_failed_and_pre_stop_progress_are_label_free(monkeypatch):
    stop = threading.Event()
    stop.set()
    fake = SecretSearch()
    execute, call, task, messages, events = invoke_task(
        monkeypatch, fake, {'queries': [{'query': SECRET_QUERY},
                                        {'query': SECRET_URL}]}, abort=stop)
    assert execute(0, call) is None

    frames = progress(events)
    assert len(frames) == 2
    assert all(event['batchOk'] is False for event in frames)
    assert all('cancelled' in event['detail'] for event in frames)
    for event in frames:
        assert_label_free(event)
    assert fake.calls == []
    assert not any(event['type'] == 'tool_done' for event in events)


def test_invalid_occurrences_are_counted_without_echo(monkeypatch):
    fake = SecretSearch()
    execute, call, task, messages, events = invoke_task(
        monkeypatch, fake, {'queries': [
            {'query': '   '}, {'query': SECRET_QUERY}, 17,
        ]}, contracts=False)
    execute(0, call)

    frames = progress(events)
    assert len(frames) == 3
    assert all(event['batchTotal'] == 3 for event in frames)
    for event in frames:
        assert_label_free(event)
    assert [query for query in fake.calls] == [SECRET_QUERY]


def test_101_progress_frames_are_complete_and_label_free(monkeypatch):
    fake = SecretSearch()
    queries = [{'query': f'{SECRET_QUERY} #{index}'} for index in range(101)]
    execute, call, task, messages, events = invoke_task(
        monkeypatch, fake, {'queries': queries})
    execute(0, call)

    frames = progress(events)
    assert len(frames) == 101
    assert all(event['batchTotal'] == 101 for event in frames)
    assert sorted(event['batchDone'] for event in frames) == list(range(1, 102))
    assert {event['batchItem'] for event in frames} == {
        f'item {index}' for index in range(1, 102)}
    for event in frames:
        assert_label_free(event)
    assert len(fake.calls) == 101


def test_frozen_contract_refusal_makes_zero_provider_calls(monkeypatch):
    fake = SecretSearch()
    execute, call, task, messages, events = invoke_task(
        monkeypatch, fake, {'queries': [
            {'query': SECRET_QUERY}, {'query': 17},
        ]})
    execute(0, call)

    assert fake.calls == []
    assert progress(events) == []
    done = next(event for event in events if event['type'] == 'tool_done')
    assert done['status'] == 'rejected'


def test_research_progress_never_copies_synthetic_labels(monkeypatch):
    fake = SecretSearch(fail={SECRET_QUERY})
    execute, call, messages, events = invoke_research(
        monkeypatch, fake, {'queries': [
            {'query': SECRET_URL}, {'query': SECRET_QUERY},
        ]})
    execute(0, call)

    frames = progress(events)
    assert len(frames) == 2
    start = next(event for event in events if event['type'] == 'tool_start')
    assert all(event['toolCallId'] == start['toolCallId'] ==
               'privacy-research-call' for event in frames)
    assert all(event['roundNum'] == start['roundNum'] == 1
               for event in frames)
    for event in frames:
        assert_label_free(event)
    assert sorted(fake.calls) == sorted([SECRET_URL, SECRET_QUERY])


def test_two_owners_keep_safe_ordinals_and_do_not_cross(monkeypatch):
    fake = SecretSearch()
    monkeypatch.setattr(tools, 'load_paper_search_backend', fake.backend)
    _, documents = tools.freeze_paper_tool_epoch(
        tools.build_research_tool_schemas())
    shim = {'_toolContractDocumentsByName': documents}
    collected = {}

    def run(owner, query):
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
                {'query': query}, {'query': query + ' duplicate'}]})}})
        collected[owner] = events

    threads = [
        threading.Thread(target=run, args=('a', SECRET_QUERY)),
        threading.Thread(target=run, args=('b', SECRET_URL)),
    ]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join(10)
        assert not thread.is_alive()

    for owner in ('a', 'b'):
        frames = progress(collected[owner])
        assert len(frames) == 2
        assert all(event['toolCallId'] == f'call-{owner}' for event in frames)
        assert sorted(event['batchDone'] for event in frames) == [1, 2]
        assert {event['batchItem'] for event in frames} == {'item 1', 'item 2'}
        for event in frames:
            assert_label_free(event)


def test_failure_before_stop_is_failed_not_cancelled(monkeypatch):
    stop = threading.Event()
    fake = SecretSearch(fail={SECRET_QUERY})
    real_abort_probe = tools._paper_batch_aborted

    def abort_after_failure(abort):
        # The provider has already raised; Stop arrives only now. The failure
        # must keep its own classification instead of inheriting the later Stop.
        stop.set()
        return real_abort_probe(abort)

    monkeypatch.setattr(tools, '_paper_batch_aborted', abort_after_failure)
    execute, call, task, messages, events = invoke_task(
        monkeypatch, fake, {'queries': [{'query': SECRET_QUERY}]}, abort=stop)
    assert execute(0, call) is None
    assert fake.calls == [SECRET_QUERY]
    frames = progress(events)
    assert len(frames) == 1
    assert frames[0]['batchOk'] is False
    assert frames[0]['batchItem'] == 'item 1'
    assert frames[0]['detail'].endswith(' · failed')
    assert not any(event['type'] == 'tool_done' for event in events)


def test_malformed_or_unknown_search_diagnostics_fail_closed(monkeypatch):
    fake = SecretSearch(outcomes={
        'bad-int': ([], {'reason': 123}, None, None),
        'bad-none': ([], {'reason': None}, None, None),
        'bad-list': ([], {'reason': ['synthetic']}, None, None),
        'bad-diag': ([], 'synthetic_unknown_reason', None, None),
        'empty-none': ([], None, None, None),
        'real-meta': ([{'title': 'synthetic result'}],
                      {'engine_ok': ['synthetic'], 'usable_count': 1},
                      None, None),
        'real-none': ([{'title': 'synthetic result'}], None, None, None),
    })
    queries = ['bad-int', 'bad-none', 'bad-list', 'bad-diag', 'empty-none',
               'real-meta', 'real-none']
    execute, call, task, messages, events = invoke_task(
        monkeypatch, fake, {'queries': [{'query': query} for query in queries]})
    execute(0, call)

    frames = {event['batchItem']: event for event in progress(events)}
    assert set(frames) == {f'item {index}' for index in range(1, 8)}
    for index in range(1, 6):
        assert frames[f'item {index}']['batchOk'] is False
        assert frames[f'item {index}']['detail'].endswith(' · failed')
    for index in range(6, 8):
        assert frames[f'item {index}']['batchOk'] is True
        assert frames[f'item {index}']['detail'].endswith(' · ok')
    encoded = json.dumps(progress(events), ensure_ascii=False)
    assert 'synthetic_unknown_reason' not in encoded
    assert sorted(fake.calls) == sorted(queries)


@pytest.mark.parametrize('lane', ['paper', 'research'])
def test_stale_producer_cannot_append_to_replaced_owner(monkeypatch, lane):
    import uuid

    from lib.paper import recommend_runtime, report_runtime

    runtime = (report_runtime._report_runtime if lane == 'paper'
               else recommend_runtime._recommend_runtime)
    append = (report_runtime._append_report_event if lane == 'paper'
              else recommend_runtime._append_recommend_event)
    task_id = f'privacy-stale-{lane}-{uuid.uuid4().hex}'
    old = runtime.create(user_id=771, task_id=task_id)
    runtime.update_fields(task_id, fields={
        'task_id': task_id, 'round_counter': 0, 'tool_rounds': []})
    fake = SecretSearch()
    monkeypatch.setattr(tools, 'load_paper_search_backend', fake.backend)
    _, documents = tools.freeze_paper_tool_epoch(
        tools.build_research_tool_schemas())
    messages = []
    if lane == 'paper':
        execute = tools.make_paper_task_tool_executor(
            old, messages, user_question='synthetic',
            abort_signal=threading.Event(),
            exec_shim={'_toolContractDocumentsByName': documents},
            result_budget=tools.PaperToolResultBudgetV2(),
            paper_tool_executor=tools.execute_paper_tool,
            on_tool_event=lambda event: append(old, event),
            log_prefix='[Paper:Privacy]')
    else:
        execute = tools.make_research_tool_executor(
            messages, user_question='synthetic',
            abort_signal=AbortSignal.never(),
            result_budget=tools.PaperToolResultBudgetV2(),
            paper_tool_executor=tools.execute_paper_tool,
            on_tool_event=lambda event: append(old, event),
            contract_documents_for_round=lambda _round: documents)
    runtime.finish(task_id, result='synthetic terminal')
    replacement = runtime.create(user_id=772, task_id=task_id)
    runtime.update_fields(task_id, fields={
        'task_id': task_id, 'round_counter': 0, 'tool_rounds': []})
    execute(0, {'id': 'stale-call', 'function': {
        'name': 'web_search',
        'arguments': json.dumps({'queries': [{'query': 'synthetic'}]})}})

    assert runtime.get_owned(task_id, user_id=772) is replacement
    assert [event for event in runtime.poll(task_id, 0)['events']
            if event.get('type') == 'tool_progress'] == []
