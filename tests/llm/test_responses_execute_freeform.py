"""Responses custom execute: route-gated declaration, normalization, and replay."""
from copy import deepcopy
import json
import time

import pytest

from lib.llm._sse_core import SSEAccumulator
from lib.llm.diagnostics import RawSSEDumper
from lib.llm.responses_outbound import (ResponsesSSETranslator,
    openai_body_to_responses, openai_body_to_responses_checked,
    responses_response_to_openai)
from lib.llm.route_features import route_feature

pytestmark = pytest.mark.unit

FEATURE = 'responses_custom_tool'
PROFILE = {'features': {FEATURE: 'supported'}}
RAW = 'read_files(path="a\\b\n中")\n'
TOOL = {'type': 'function', 'function': {'name': 'execute',
    'description': 'Run a call', 'parameters': {'type': 'object'},
    'x-tofu-freeform': True}}


def _body(messages=None, tool=TOOL, profile=PROFILE):
    return {'model': 'example', 'messages': messages or [], 'tools': [deepcopy(tool)],
            '_route_inference_profile': deepcopy(profile)}


def _custom(raw=RAW):
    return {'type': 'custom_tool_call', 'id': 'ctc-1', 'call_id': 'call-1',
            'name': 'execute', 'input': raw, 'status': 'completed'}


def _function():
    return {'type': 'function_call', 'id': 'fc-2', 'call_id': 'call-2',
            'name': 'execute', 'arguments': '{"calls":[]}', 'status': 'completed'}


def _receive(output, stream):
    response = {'status': 'completed', 'output': deepcopy(output)}
    if not stream:
        result = responses_response_to_openai(response, allowed_custom_names={'execute'})
        return result['choices'][0]['message']
    body = _body()
    translator = ResponsesSSETranslator(allowed_custom_names={'execute'})
    acc = SSEAccumulator(body, 'test', RawSSEDumper('example', 'test', body),
                         translator, time.time())
    for index, item in enumerate(output):
        start = dict(item)
        if item['type'] == 'custom_tool_call':
            start['input'] = ''
        acc.feed_line('data: ' + json.dumps({'type': 'response.output_item.added',
            'output_index': index, 'item': start}))
        if item['type'] == 'custom_tool_call':
            for delta in (item['input'][:5], item['input'][5:]):
                acc.feed_line('data: ' + json.dumps({'type': 'response.custom_tool_call_input.delta',
                    'item_id': item['id'], 'output_index': index, 'delta': delta}))
            acc.feed_line('data: ' + json.dumps({'type': 'response.custom_tool_call_input.done',
                'item_id': item['id'], 'output_index': index, 'input': item['input']}))
        acc.feed_line('data: ' + json.dumps({'type': 'response.output_item.done',
            'output_index': index, 'item': item}))
    acc.feed_line('data: ' + json.dumps({'type': 'response.completed', 'response': response}))
    return acc.finalize()[0]


def test_explicit_feature_and_marker_are_both_required():
    assert route_feature(PROFILE, FEATURE, protocol='responses') is True
    assert route_feature(PROFILE, FEATURE, protocol='openai') is False
    assert route_feature(PROFILE, FEATURE, protocol='responses', oauth='codex') is False
    for profile, tool, expected in [
        (PROFILE, TOOL, 'custom'), ({}, TOOL, 'function'),
        ({'features': {FEATURE: 'unknown'}}, TOOL, 'function'),
        (PROFILE, {'type': 'function', 'function': {'name': 'execute', 'parameters': {}}}, 'function'),
        (PROFILE, {'type': 'function', 'function': {'name': 'other', 'parameters': {},
          'x-tofu-freeform': True}}, 'function'),
    ]:
        wire, _ = openai_body_to_responses(_body(tool=tool, profile=profile))
        assert wire['tools'][0]['type'] == expected
        assert 'x-tofu-freeform' not in json.dumps(wire)
        if expected == 'custom':
            assert wire['tools'][0] == {'type': 'custom', 'name': 'execute', 'description': 'Run a call'}


@pytest.mark.parametrize('stream', [False, True])
def test_normalize_and_replay_custom_and_old_function_by_occurrence(stream):
    message = _receive([_custom(), _function()], stream)
    calls = message['tool_calls']
    assert [json.loads(call['function']['arguments']) for call in calls] == [
        {'input': RAW}, {'calls': []}]
    before = deepcopy(message)
    messages = [{'role': 'user', 'content': 'run'}, message,
        {'role': 'tool', 'tool_call_id': 'call-1', 'content': 'one'},
        {'role': 'tool', 'tool_call_id': 'call-2', 'content': 'two'}]
    wire, _ = openai_body_to_responses(_body(messages))
    assert wire['input'][1:] == [
        {'type': 'custom_tool_call', 'call_id': 'call-1', 'name': 'execute', 'input': RAW},
        {'type': 'function_call', 'call_id': 'call-2', 'name': 'execute', 'arguments': '{"calls":[]}'},
        {'type': 'custom_tool_call_output', 'call_id': 'call-1', 'output': 'one'},
        {'type': 'function_call_output', 'call_id': 'call-2', 'output': 'two'}]
    assert message == before
    portable, _ = openai_body_to_responses(_body(messages, profile={}))
    assert [x['type'] for x in portable['input'][1:]] == [
        'function_call', 'function_call', 'function_call_output', 'function_call_output']


@pytest.mark.parametrize('stream', [False, True])
def test_modified_call_cannot_replay_saved_custom_bytes(stream):
    message = _receive([_custom()], stream)
    message['tool_calls'][0]['function']['arguments'] = '{"input":"changed"}'
    result = openai_body_to_responses_checked(_body([message]))
    assert result.payload is None
    assert result.validation_issues == ('native_replay_projection_mismatch',)


def test_unadvertised_custom_calls_are_rejected():
    result = responses_response_to_openai({'status': 'completed', 'output': [_custom()]})
    assert result['error']['type'] == 'invalid_response'
    translator = ResponsesSSETranslator()
    result = translator.translate(json.dumps({'type': 'response.output_item.added', 'item': _custom()}))
    assert result[0]['error']['type'] == 'server_error'


def test_stream_rejects_cross_kind_and_inconsistent_custom_input():
    tr = ResponsesSSETranslator(allowed_custom_names={'execute'})
    start = dict(_custom(), input='')
    tr.translate(json.dumps({'type': 'response.output_item.added', 'output_index': 0, 'item': start}))
    tr.translate(json.dumps({'type': 'response.custom_tool_call_input.delta', 'output_index': 0,
                             'item_id': 'ctc-1', 'delta': 'abc'}))
    result = tr.translate(json.dumps({'type': 'response.custom_tool_call_input.done',
        'output_index': 0, 'item_id': 'ctc-1', 'input': 'abd'}))
    assert result[0]['error']['type'] == 'server_error'


def test_websocket_continuation_matches_custom_call_and_output():
    from lib.llm import responses_websocket as ws
    before = {'model': 'm', 'store': False, 'input': [{'type': 'message', 'role': 'user', 'content': []}]}
    call = _custom()
    session = ws._Session(connection=None, previous_response_id='resp', last_request=before, last_output=[call])
    replay = {k: v for k, v in call.items() if k not in ('id', 'status')}
    output = {'type': 'custom_tool_call_output', 'call_id': 'call-1', 'output': 'one'}
    after = dict(before, input=[*before['input'], replay, output])
    assert ws._continuation_input(session, after) == ([output], '')
    altered = dict(after, input=[*before['input'], dict(replay, input='different'), output])
    assert ws._continuation_input(session, altered)[0] is None


@pytest.mark.parametrize('stream', [False, True])
def test_mixed_message_order_with_opaque_reasoning_and_custom_calls(stream):
    output = [
        {'type': 'reasoning', 'id': 'r1', 'encrypted_content': 'cipher', 'summary': []},
        _custom(),
        {'type': 'message', 'role': 'assistant', 'content': [{'type': 'output_text', 'text': 'middle'}]},
        _function(),
    ]
    message = _receive(output, stream)
    messages = [{'role': 'user', 'content': 'go'}, message,
                {'role': 'tool', 'tool_call_id': 'call-1', 'content': 'ok'},
                {'role': 'tool', 'tool_call_id': 'call-2', 'content': 'ok'}]
    body = _body(messages, profile={'features': {FEATURE: 'supported', 'responses_reasoning_replay': 'supported'}})
    wire, _ = openai_body_to_responses(body)
    assert [item['type'] for item in wire['input']] == ['message', 'reasoning',
        'custom_tool_call', 'message', 'function_call', 'custom_tool_call_output', 'function_call_output']


def test_stream_rejects_missing_terminal_custom_item_and_cross_kind_event():
    tr = ResponsesSSETranslator(allowed_custom_names={'execute'})
    start = dict(_custom(), input='')
    tr.translate(json.dumps({'type': 'response.output_item.added', 'output_index': 0, 'item': start}))
    result = tr.translate(json.dumps({'type': 'response.function_call_arguments.delta',
        'output_index': 0, 'delta': 'abc'}))
    assert result[0]['error']['type'] == 'server_error'
    tr.translate(json.dumps({'type': 'response.custom_tool_call_input.done',
        'output_index': 0, 'input': ''}))
    result = tr.translate(json.dumps({'type': 'response.completed',
        'response': {'status': 'completed', 'output': []}}))
    assert result[0]['error']['type'] == 'server_error'


def test_nonstream_rejects_missing_or_nontext_custom_input():
    for item in [dict(_custom(), input=None), {k: v for k, v in _custom().items() if k != 'input'}]:
        result = responses_response_to_openai({'status': 'completed', 'output': [item]},
                                              allowed_custom_names={'execute'})
        assert result['error']['type'] == 'invalid_response'


def test_chat_projection_strips_marker_without_mutating_the_source():
    from lib.llm.openai_outbound import openai_body_to_chat
    body = _body([{'role': 'user', 'content': 'hello'}])
    original = deepcopy(body)
    wire = openai_body_to_chat(body)
    assert wire['tools'][0]['type'] == 'function'
    assert 'x-tofu-freeform' not in json.dumps(wire)
    assert body == original


def test_nonstream_http_keeps_custom_replay_witness(monkeypatch):
    import importlib
    chat_mod = importlib.import_module('lib.llm.chat')
    captured = {}
    class Response:
        status_code = 200
        headers = {}
        text = '{}'
        def json(self):
            return {'status': 'completed', 'output': [_custom()],
                    'usage': {'input_tokens': 3, 'output_tokens': 2}}
    def post(url, **kwargs):
        captured['body'] = json.loads(kwargs['data'])
        return Response()
    monkeypatch.setattr(chat_mod, 'http_post', post)
    _, usage = chat_mod.chat([{'role': 'user', 'content': 'go'}], 'example',
        api_key='k', base_url='https://example.com/v1', api_protocol='responses',
        inference_profile=PROFILE, extra={'tools': [deepcopy(TOOL)]})
    assert captured['body']['tools'][0]['type'] == 'custom'
    assert json.loads(usage['_tool_calls'][0]['function']['arguments']) == {'input': RAW}
    message = {'role': 'assistant', 'tool_calls': usage['_tool_calls'],
               '_responses_items': usage['_responses_items']}
    messages = [message, {'role': 'tool', 'tool_call_id': 'call-1', 'content': 'ok'}]
    replay, _ = openai_body_to_responses(_body(messages))
    assert [item['type'] for item in replay['input']] == ['custom_tool_call', 'custom_tool_call_output']


def test_real_websocket_sends_custom_result_incrementally(monkeypatch):
    from lib.llm._sse_core import prepare_request
    from lib.llm import responses_websocket as ws
    from tests.llm.test_responses_websocket import _ScriptedConnection, _install_connection, _text_round
    ws._sessions().clear()
    ws._disabled_tasks().clear()
    call = _custom()
    events = [
        {'type': 'response.output_item.added', 'output_index': 0, 'item': dict(call, input='')},
        {'type': 'response.custom_tool_call_input.delta', 'output_index': 0, 'item_id': call['id'], 'delta': RAW},
        {'type': 'response.custom_tool_call_input.done', 'output_index': 0, 'item_id': call['id'], 'input': RAW},
        {'type': 'response.output_item.done', 'output_index': 0, 'item': call},
        {'type': 'response.completed', 'response': {'id': 'resp-freeform', 'status': 'completed', 'output': [call]}},
    ]
    connection = _ScriptedConnection(events, _text_round())
    _install_connection(ws, monkeypatch, connection)
    profile = {'features': {FEATURE: 'supported', 'responses_websocket': 'supported'}}
    initial = _body([{'role': 'user', 'content': 'go'}], profile=profile)
    initial.update(_task_id='test-custom-ws', _responses_transport='websocket')
    try:
        plan = prepare_request(initial, api_key='k', base_url='https://example.com/v1', api_protocol='responses')
        assert plan.responses_transport == 'websocket'
        message, finish, _ = ws.stream_responses_websocket(plan)
        assert finish == 'tool_calls'
        assert json.loads(message['tool_calls'][0]['function']['arguments']) == {'input': RAW}
        followup = deepcopy(initial)
        followup['messages'].extend([message, {'role': 'tool', 'tool_call_id': 'call-1', 'content': 'ok'}])
        plan = prepare_request(followup, api_key='k', base_url='https://example.com/v1', api_protocol='responses')
        ws.stream_responses_websocket(plan)
        assert connection.sent[1]['previous_response_id'] == 'resp-freeform'
        assert connection.sent[1]['input'] == [{'type': 'custom_tool_call_output', 'call_id': 'call-1', 'output': 'ok'}]
    finally:
        ws.release_task_websockets('test-custom-ws')


@pytest.mark.parametrize('stream', [False, True])
def test_custom_witness_rejects_tampered_occurrence_indices(stream):
    message = _receive([_custom(), _function()], stream)
    marker = next(item for item in message['_responses_items'] if item['type'] == 'tofu_custom_call_projection')
    marker['indices'] = [1]
    result = openai_body_to_responses_checked(_body([message]))
    assert result.validation_issues == ('native_replay_projection_mismatch',)


def test_alias_for_mixed_historical_function_is_restored_and_respelt():
    long_name = 'other_' + 'z' * 80
    other = {'type': 'function', 'function': {'name': long_name, 'parameters': {'type': 'object'}}}
    body = _body([{'role': 'user', 'content': 'go'}])
    body['tools'].append(other)
    wire, reverse = openai_body_to_responses(body)
    alias = next(iter(reverse))
    assert reverse[alias] == long_name
    old = dict(_function(), name=alias)
    result = responses_response_to_openai({'status': 'completed', 'output': [_custom(), old]},
        tool_name_reverse=reverse, allowed_custom_names={'execute'})
    message = result['choices'][0]['message']
    assert message['tool_calls'][1]['function']['name'] == long_name
    body['messages'].extend([message,
        {'role': 'tool', 'tool_call_id': 'call-1', 'content': 'one'},
        {'role': 'tool', 'tool_call_id': 'call-2', 'content': 'two'}])
    replay, _ = openai_body_to_responses(body)
    calls = [item for item in replay['input'] if item['type'] in ('custom_tool_call', 'function_call')]
    assert [(item['type'], item['name']) for item in calls] == [('custom_tool_call', 'execute'), ('function_call', alias)]


@pytest.mark.parametrize('stream', [False, True])
@pytest.mark.parametrize('enabled', [False, True])
def test_order_is_preserved_when_optional_reasoning_cannot_be_replayed(stream, enabled):
    output = [_custom(), {'type': 'reasoning', 'id': 'r', 'summary': []},
        {'type': 'message', 'role': 'assistant', 'content': [{'type': 'output_text', 'text': 'after'}]}, _function()]
    message = _receive(output, stream)
    messages = [message, {'role': 'tool', 'tool_call_id': 'call-1', 'content': 'ok'},
                {'role': 'tool', 'tool_call_id': 'call-2', 'content': 'ok'}]
    body = _body(messages, profile=PROFILE if enabled else {})
    wire, _ = openai_body_to_responses(body)
    expected_first = 'custom_tool_call' if enabled else 'function_call'
    expected_output = 'custom_tool_call_output' if enabled else 'function_call_output'
    assert [item['type'] for item in wire['input']] == [
        expected_first, 'message', 'function_call', expected_output, 'function_call_output']


def test_reasoning_retirement_preserves_custom_call_interleaving_and_tamper_checks():
    from lib.llm.responses_replay import retire_rejected_reasoning_state
    output = [_custom(), {'type': 'reasoning', 'id': 'r', 'encrypted_content': 'cipher', 'summary': []},
        {'type': 'message', 'role': 'assistant', 'content': [{'type': 'output_text', 'text': 'after'}]}, _function()]
    message = _receive(output, False)
    assert retire_rejected_reasoning_state([message]) == 1
    messages = [message, {'role': 'tool', 'tool_call_id': 'call-1', 'content': 'ok'},
                {'role': 'tool', 'tool_call_id': 'call-2', 'content': 'ok'}]
    wire, _ = openai_body_to_responses(_body(messages))
    assert [item['type'] for item in wire['input']] == ['custom_tool_call', 'message', 'function_call',
        'custom_tool_call_output', 'function_call_output']
    message['content'] = 'changed'
    assert openai_body_to_responses_checked(_body(messages)).validation_issues == ('native_replay_projection_mismatch',)


@pytest.mark.parametrize('stream', [False, True])
def test_persisted_round_reconstruction_preserves_custom_occurrence(stream):
    from lib.tasks_pkg.conv_message_builder._toolcalls import _reconstruct_tool_call_messages
    message = _receive([_custom(), _function()], stream)
    rounds = []
    for index, call in enumerate(message['tool_calls']):
        rounds.append({'toolCallId': call['id'], 'toolName': call['function']['name'],
            'status': 'done', 'toolContent': str(index), 'toolArgs': call['function']['arguments'],
            'llmRound': 1, **({'_responsesItems': message['_responses_items']} if index == 0 else {})})
    restored = _reconstruct_tool_call_messages(rounds)
    wire, _ = openai_body_to_responses(_body(restored))
    assert [item['type'] for item in wire['input']] == ['custom_tool_call', 'function_call',
        'custom_tool_call_output', 'function_call_output']
    assert wire['input'][0]['input'] == RAW


def test_non_utf8_custom_input_fails_before_canonical_dispatch():
    invalid = _custom('\ud800')
    result = responses_response_to_openai({'status': 'completed', 'output': [invalid]},
                                          allowed_custom_names={'execute'})
    assert result['error']['type'] == 'invalid_response'
    translator = ResponsesSSETranslator(allowed_custom_names={'execute'})
    translator.translate(json.dumps({'type': 'response.output_item.added', 'item': dict(invalid, input='')}))
    result = translator.translate(json.dumps({'type': 'response.custom_tool_call_input.done', 'input': '\ud800'}))
    assert result[0]['error']['type'] == 'server_error'


def test_incomplete_custom_item_never_becomes_an_executable_call():
    incomplete = dict(_custom(), status='in_progress')
    result = responses_response_to_openai({'status': 'completed', 'output': [incomplete]},
                                          allowed_custom_names={'execute'})
    assert result['error']['type'] == 'invalid_response'
    translator = ResponsesSSETranslator(allowed_custom_names={'execute'})
    translator.translate(json.dumps({'type': 'response.output_item.added', 'item': dict(incomplete, input='')}))
    result = translator.translate(json.dumps({'type': 'response.output_item.done', 'item': incomplete}))
    assert result[0]['error']['type'] == 'server_error'
