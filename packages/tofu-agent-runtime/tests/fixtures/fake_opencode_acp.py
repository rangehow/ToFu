#!/usr/bin/env python3
import json, os, sys

trace_path = os.environ['FAKE_OPENCODE_TRACE']


def trace(row):
    with open(trace_path, 'a', encoding='utf-8') as handle:
        handle.write(json.dumps(row, sort_keys=True) + '\n')


def send(row):
    sys.stdout.write(json.dumps(row) + '\n')
    sys.stdout.flush()


session_id = 'ses_opencode_1'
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
                'mcpCapabilities': {'http': True, 'sse': False},
                'promptCapabilities': {'embeddedContext': True, 'image': True},
                'sessionCapabilities': {
                    'resume': {}, 'close': {}, 'fork': {}, 'list': {},
                    'delete': {}, 'additionalDirectories': {}},
            },
            'authMethods': [{'id': 'opencode-login', 'name': 'Login with opencode'}],
            '_meta': {'steering': {'supported': True}},
            'agentInfo': {'name': 'OpenCode', 'version': '2.4.1'}}})
    elif method == 'session/new':
        send({'jsonrpc': '2.0', 'id': message['id'], 'result': {
            'sessionId': session_id,
            'configOptions': [{
                'id': 'model', 'name': 'Model', 'category': 'model',
                'type': 'select', 'currentValue': 'opencode/model-a',
                'options': [
                    {'value': 'opencode/model-a', 'name': 'opencode/Model A'},
                    {'value': 'opencode/model-b', 'name': 'opencode/Model B'},
                ]}]}})
    elif method == 'session/prompt':
        send({'jsonrpc': '2.0', 'method': 'session/update', 'params': {
            'sessionId': session_id,
            'update': {'sessionUpdate': 'agent_message_chunk',
                       'content': {'type': 'text', 'text': 'opencode reply'}}}})
        send({'jsonrpc': '2.0', 'id': message['id'],
              'result': {'stopReason': 'end_turn'}})
    elif method == 'session/fork':
        send({'jsonrpc': '2.0', 'id': message['id'],
              'result': {'sessionId': 'ses_opencode_fork'}})
    elif method == 'session/list':
        send({'jsonrpc': '2.0', 'id': message['id'], 'result': {
            'sessions': [{'sessionId': session_id, 'cwd': params.get('cwd', '')}]}})
    elif method == 'session/delete':
        send({'jsonrpc': '2.0', 'id': message['id'], 'result': {}})
    elif method == 'session/close':
        send({'jsonrpc': '2.0', 'id': message['id'], 'result': {}})
    elif method == 'session/resume':
        send({'jsonrpc': '2.0', 'id': message['id'],
              'result': {'sessionId': params.get('sessionId', session_id)}})
    elif method == 'session/cancel':
        trace({'cancelled': params.get('sessionId')})
    else:
        send({'jsonrpc': '2.0', 'id': message.get('id'),
              'error': {'code': -32601, 'message': 'Method not supported'}})
