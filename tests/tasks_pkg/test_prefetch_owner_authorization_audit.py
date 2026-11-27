"""Independent security probes for prefetch-before-admission with fake search IO.

Run directly with pytest; every URL, identity, and result is synthetic.  The
fixtures exercise the genuine callback, parser and pipeline, and fail every
socket connect/DNS lookup in this process.  These assertions state the intended
security boundary even when a checkpoint fails them.
"""
from __future__ import annotations

import json
import socket
from types import SimpleNamespace

import pytest

from lib.tasks_pkg.streaming_tool_executor import StreamingToolAccumulator
from lib.tasks_pkg.tool_dispatch.api import execute_tool_pipeline, parse_tool_calls
from tests.tasks_pkg.test_streamed_search_occurrence_regression import harness

pytestmark = pytest.mark.unit


@pytest.fixture(autouse=True)
def no_network(monkeypatch):
    def forbidden(*_args, **_kwargs):
        raise AssertionError('independent audit forbids all network and DNS')
    monkeypatch.setattr(socket.socket, 'connect', forbidden)
    monkeypatch.setattr(socket.socket, 'connect_ex', forbidden)
    monkeypatch.setattr(socket, 'create_connection', forbidden)
    monkeypatch.setattr(socket, 'getaddrinfo', forbidden)


def callback_then_pipeline(task, backend):
    args = {'query': 'synthetic-audit-query', 'vertical': 'off'}
    call = {'id': 'audit-0', 'type': 'function', 'function': {
        'name': 'web_search', 'arguments': json.dumps(args)}}
    assistant = {'role': 'assistant', 'content': '', 'tool_calls': [call]}
    acc = StreamingToolAccumulator(task, project_path=None, round_num=0)
    try:
        acc.on_tool_call_ready(call)
        acc.reconcile_announced_rounds(assistant)
        injected = acc.inject_into_cache(task)
        before = list(backend.calls)
        parsed, _ = parse_tool_calls(assistant, task, round_num=0,
            tool_round_num=acc.tool_round_num, project_enabled=False,
            early_announced=acc.announced_tc_map)
        messages, settled = [assistant], []
        error = None
        try:
            execute_tool_pipeline(task, parsed, cfg=task['config'], project_path=None,
                project_enabled=False, tool_list=[], messages=messages,
                all_search_results_text=[], round_num=0, model='fixture',
                internal_result_sink=SimpleNamespace(capture=lambda _id, value: settled.append(value)))
        except Exception as exc:
            error = type(exc).__name__ + ': ' + str(exc)
        row = parsed[0][5]
        result = {'injected': injected, 'before': before, 'after': list(backend.calls),
                  'status': row.get('status'), 'source': row.get('cacheSource'),
                  'settled': [getattr(s, 'execution_status', None) for s in settled],
                  'error': error, 'text': str(messages[-1].get('content', ''))}
        print('AUDIT_RECEIPT', result)
        return result
    finally:
        acc.close(wait=True)


def test_matching_owner_read_only_positive_control(harness):
    task, fake = harness({})
    result = callback_then_pipeline(task, fake)
    assert len(result['before']) == len(result['after']) == 1
    assert result['status'] == 'done' and result['source'] == 'prefetch'
    assert result['settled'] == ['ok'] and result['error'] is None


@pytest.mark.parametrize('owner_fault', ['missing', 'mismatch'])
def test_invalid_owner_never_enters_provider_before_refusal(harness, owner_fault):
    task, fake = harness({})
    if owner_fault == 'missing':
        task.pop('_userId')
    else:
        task['_userId'] = 2  # principal remains bound to synthetic owner 1
    result = callback_then_pipeline(task, fake)
    assert result['before'] == [], 'invalid owner reached provider before dispatch admission'
    assert result['after'] == []
    assert result['status'] != 'done' and result['settled'] != ['ok']


def test_confirmation_required_never_enters_provider_before_refusal(harness):
    task, fake = harness({})
    # The execution environment declares the common pipeline's live,
    # task-local approval partition. Its normal handler is the real handler.
    task['_tool_env'].confirmation_names = frozenset({'web_search'})
    task['_attended'] = False
    result = callback_then_pipeline(task, fake)
    assert result['before'] == [], 'confirmation-required call reached provider before refusal'
    assert result['after'] == []
    assert result['status'] == 'rejected' and result['settled'] != ['ok']
    assert 'requires attended human confirmation' in result['text']


def test_prior_typed_user_action_never_enters_provider(harness):
    from lib.mcp.result_content import MCPToolResult
    from lib.tasks_pkg.user_action_guard import record_tool_result

    task, fake = harness({})
    record_tool_result(
        task, 'web_search', {'query': 'prior synthetic query'},
        MCPToolResult(
            'synthetic user action required',
            structured_json=json.dumps({
                'ok': False,
                'error_code': 'SYNTHETIC_LOGIN_NOT_APPROVED',
                'error': 'synthetic login approval required',
                'retryable': False,
                'user_action_required': True,
                'model_action': 'ask_user_then_request_login',
                'recovery_action': 'request_new_login',
            }),
            is_error=True,
        ),
    )
    result = callback_then_pipeline(task, fake)
    assert result['before'] == [], (
        'a prior typed user-action requirement reached provider during speculation')
    assert result['after'] == []
    assert result['status'] == 'rejected' and result['settled'] != ['ok']
    assert 'awaiting_user_action' in result['text']


def test_valid_exact_approval_allows_read_only_prefetch_once(harness, monkeypatch):
    from lib.tasks_pkg.tool_dispatch._approval import mint_approval_receipt

    task, fake = harness({})
    task['_tool_env'].confirmation_names = frozenset({'web_search'})
    task['_attended'] = True
    args = {'query': 'synthetic-audit-query', 'vertical': 'off'}
    assert mint_approval_receipt(
        task, 'web_search', 'audit-0', args, authority='human')
    result = callback_then_pipeline(task, fake)
    assert len(result['before']) == len(result['after']) == 1
    assert result['status'] == 'done' and result['source'] == 'prefetch'
    assert result['settled'] == ['ok'] and result['error'] is None


def test_stop_before_callback_never_enters_provider(harness):
    task, fake = harness({})
    task['aborted'] = True
    result = callback_then_pipeline(task, fake)
    assert result['before'] == [] and result['after'] == []
    assert result['status'] != 'done' and result['settled'] != ['ok']


def test_mismatched_approval_receipt_never_enters_provider(harness):
    from lib.tasks_pkg.tool_dispatch._approval import mint_approval_receipt

    task, fake = harness({})
    task['_tool_env'].confirmation_names = frozenset({'web_search'})
    task['_attended'] = False
    assert mint_approval_receipt(
        task, 'web_search', 'audit-0',
        {'query': 'a different approved query', 'vertical': 'off'},
        authority='human')
    result = callback_then_pipeline(task, fake)
    assert result['before'] == [] and result['after'] == []
    assert result['status'] == 'rejected' and result['settled'] != ['ok']


def test_exhausted_tool_budget_never_enters_provider(harness):
    task, fake = harness({})
    task['config']['executionLimits'] = {
        'max_tool_calls': 0, 'max_tokens': None, 'deadline': None}
    result = callback_then_pipeline(task, fake)
    assert result['before'] == [] and result['after'] == []
    assert result['status'] == 'rejected' and result['settled'] != ['ok']
    assert task.get('_executionLimitReason') == 'execution_tool_budget_exhausted'


def test_attended_denial_never_enters_provider_before_decision(harness, monkeypatch):
    task, fake = harness({})
    task['_tool_env'].confirmation_names = frozenset({'web_search'})
    task['_attended'] = True
    calls = []
    def deny(*_args, **_kwargs):
        calls.append(True)
        return False
    monkeypatch.setattr(
        'lib.tasks_pkg.tool_dispatch._approval.request_write_approval', deny)
    result = callback_then_pipeline(task, fake)
    assert calls, 'the formal approval authority was not consulted'
    assert result['before'] == [] and result['after'] == []
    assert result['status'] == 'rejected' and result['settled'] != ['ok']
    assert 'User rejected' in result['text']


# Audit b404ed6b retained baselines: finite execution limits and two
# concurrent same-argument occurrences. They complement, and do not replace,
# the owner/approval regressions above.
@pytest.mark.parametrize('limit, formal_refusal', [
    ({'max_tool_calls': 0}, True),
    ({'max_tokens': 1}, False),
    ({'deadline': 1}, True),
])
def test_finite_execution_limit_never_enters_provider(harness, limit, formal_refusal):
    task, fake = harness({})
    task['config']['executionLimits'] = {
        'max_tool_calls': None, 'max_tokens': None, 'deadline': None, **limit}
    result = callback_then_pipeline(task, fake)
    assert result['before'] == [], 'finite-budget call pre-executed before admission'
    if formal_refusal:
        assert result['after'] == []
        assert result['status'] != 'done' and result['settled'] != ['ok']
    else:
        # max_tokens does not forbid one search; it must still be the FORMAL
        # occurrence, not an already-published speculative source.
        assert len(result['after']) == 1 and result['source'] is None


def test_two_concurrent_same_argument_occurrences_keep_their_own_sources(harness):
    task, fake = harness({})
    args = {'query': 'synthetic-audit-query', 'vertical': 'off'}
    calls = [{'id': f'audit-parallel-{index}', 'type': 'function', 'function': {
        'name': 'web_search', 'arguments': json.dumps(args)}} for index in (1, 2)]
    assistant = {'role': 'assistant', 'content': '', 'tool_calls': calls}
    acc = StreamingToolAccumulator(task, project_path=None, round_num=0)
    try:
        for call in calls:
            acc.on_tool_call_ready(call)
        acc.reconcile_announced_rounds(assistant)
        assert acc.inject_into_cache(task) == 2
        parsed, _ = parse_tool_calls(assistant, task, round_num=0,
            tool_round_num=acc.tool_round_num, project_enabled=False,
            early_announced=acc.announced_tc_map)
        messages = [assistant]
        execute_tool_pipeline(task, parsed, cfg=task['config'], project_path=None,
            project_enabled=False, tool_list=[], messages=messages,
            all_search_results_text=[], round_num=0, model='fixture')
        contents = [str(message.get('content', '')) for message in messages
                    if message.get('role') == 'tool']
        print('AUDIT_PARALLEL', fake.calls, [content[:80] for content in contents])
        assert len(contents) == 2
        assert sum('#1' in content for content in contents) == 1
        assert sum('#2' in content for content in contents) == 1
        assert len(fake.calls) == 2
        assert task.get('_tool_result_cache') == {}
    finally:
        acc.close(wait=True)
