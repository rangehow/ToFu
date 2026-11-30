#!/usr/bin/env python3
import json, os, sys

trace_path = os.environ['FAKE_CODEX_TRACE']
thread_id = 'thread-slow'
turn_id = 'turn-slow'


def trace(row):
    with open(trace_path, 'a', encoding='utf-8') as handle:
        handle.write(json.dumps(row, sort_keys=True) + '\n')


def send(row):
    sys.stdout.write(json.dumps(row) + '\n')
    sys.stdout.flush()


for line in sys.stdin:
    try:
        message = json.loads(line)
    except ValueError:
        continue
    method = message.get('method')
    params = message.get('params') or {}
    trace({'method': method, 'params': params})
    if method == 'initialize':
        send({'id': message['id'], 'result': {'codexHome': '', 'platformFamily': 'unix'}})
    elif method == 'initialized':
        pass
    elif method == 'model/list':
        send({'id': message['id'], 'result': {'data': [
            {'id': 'gpt-x', 'model': 'gpt-x', 'displayName': 'GPT X',
             'isDefault': True, 'hidden': False}]}})
    elif method == 'thread/start':
        send({'id': message['id'], 'result': {
            'thread': {'id': thread_id}, 'model': 'gpt-x',
            'modelProvider': 'openai', 'cwd': params.get('cwd')}})
    elif method == 'turn/start':
        send({'id': message['id'], 'result': {'turn': {
            'id': turn_id, 'status': 'inProgress', 'items': []}}})
        send({'method': 'turn/started', 'params': {
            'threadId': thread_id, 'turn': {
                'id': turn_id, 'status': 'inProgress', 'items': []}}})
        trace({'waiting_for_interrupt': True})
        while True:
            line = sys.stdin.readline()
            if not line:
                sys.exit(0)
            reply = json.loads(line)
            trace({'reply': reply})
            if reply.get('method') == 'turn/interrupt':
                send({'id': reply['id'], 'result': {}})
                send({'method': 'turn/completed', 'params': {
                    'threadId': thread_id, 'turn': {
                        'id': turn_id, 'status': 'interrupted', 'items': []}}})
                break
    elif method == 'turn/interrupt':
        send({'id': message['id'], 'result': {}})
    elif method == 'thread/unsubscribe':
        send({'id': message['id'], 'result': {}})
    else:
        send({'id': message.get('id'), 'error': {'code': -32601, 'message': 'no'}})
