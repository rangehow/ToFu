#!/usr/bin/env python3
import json, os, select, sys

trace_path = os.environ['FAKE_ACP_TRACE']


def trace(row):
    with open(trace_path, 'a', encoding='utf-8') as handle:
        handle.write(json.dumps(row, sort_keys=True) + '\n')


def send(row):
    sys.stdout.write(json.dumps(row) + '\n')
    sys.stdout.flush()


def await_reply(request_id):
    while True:
        ready, _, _ = select.select([sys.stdin], [], [], 5.0)
        if not ready:
            trace({'timeout': request_id})
            return
        line = sys.stdin.readline()
        if not line:
            return
        reply = json.loads(line)
        trace({'reply': reply})
        if reply.get('id') == request_id:
            return


session_id = 'acp-session-1'
for line in sys.stdin:
    try:
        message = json.loads(line)
    except ValueError:
        continue
    method = message.get('method')
    params = message.get('params') or {}
    trace({'method': method, 'params': params})
    if method == 'initialize':
        send({'jsonrpc': '2.0', 'id': message['id'], 'result': {
            'protocolVersion': 1,
            'agentCapabilities': {
                'loadSession': True,
                'sessionCapabilities': {'resume': {}, 'close': {}},
                '_meta': {'antigravity': {'systemPrompt': {'append': True}}}}}})
    elif method == 'session/new':
        send({'jsonrpc': '2.0', 'id': message['id'], 'result': {
            'sessionId': session_id,
            'models': {
                'currentModelId': 'gemini-x',
                'availableModels': [
                    {'modelId': 'gemini-x', 'name': 'Gemini X'},
                    {'modelId': 'claude-opus-5-5-high', 'name': 'Claude Opus 5.5 High'},
                ]}}})
    elif method == 'session/set_model':
        send({'jsonrpc': '2.0', 'id': message['id'], 'result': {}})
    elif method == 'session/resume':
        send({'jsonrpc': '2.0', 'id': message['id'], 'result': {
            'sessionId': params.get('sessionId', session_id)}})
    elif method == 'session/close':
        send({'jsonrpc': '2.0', 'id': message['id'], 'result': {}})
    elif method == 'session/prompt':
        send({'jsonrpc': '2.0', 'id': 700,
              'method': 'session/request_permission',
              'params': {'sessionId': session_id,
                         'toolCall': {'toolCallId': 'tool-1', 'title': 'write'},
                         'options': [{'optionId': 'allow-1',
                                      'kind': 'allow_once',
                                      'name': 'Allow once'},
                                     {'optionId': 'reject-1',
                                      'kind': 'reject_once',
                                      'name': 'Reject'}]}})
        await_reply(700)
        send({'jsonrpc': '2.0', 'method': 'session/update', 'params': {
            'sessionId': session_id,
            'update': {'sessionUpdate': 'agent_thought_chunk',
                       'content': {'type': 'text', 'text': 'plan step'}}}})
        send({'jsonrpc': '2.0', 'method': 'session/update', 'params': {
            'sessionId': session_id,
            'update': {'sessionUpdate': 'agent_message_chunk',
                       'content': {'type': 'text', 'text': 'fake '}}}})
        send({'jsonrpc': '2.0', 'method': 'session/update', 'params': {
            'sessionId': session_id,
            'update': {'sessionUpdate': 'agent_message_chunk',
                       'content': {'type': 'text', 'text': 'reply'}}}})
        send({'jsonrpc': '2.0', 'id': message['id'],
              'result': {'stopReason': 'end_turn'}})
    elif method == 'session/cancel':
        trace({'cancelled': params.get('sessionId')})
    else:
        send({'jsonrpc': '2.0', 'id': message.get('id'),
              'error': {'code': -32601, 'message': 'Method not supported'}})
