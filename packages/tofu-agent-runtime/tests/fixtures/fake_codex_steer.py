#!/usr/bin/env python3
import json, os, sys

trace_path = os.environ['FAKE_CODEX_TRACE']
thread_id = 'thread-steer'
turn_id = 'turn-steer'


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
    elif method == 'thread/read':
        send({'id': message['id'], 'result': {
            'thread': {'id': params.get('threadId', thread_id)}}})
    elif method == 'thread/list':
        send({'id': message['id'], 'result': {
            'data': [{'id': thread_id, 'preview': 'steerable thread'}]}})
    elif method == 'thread/start':
        send({'id': message['id'], 'result': {
            'thread': {'id': thread_id}, 'model': 'gpt-x',
            'modelProvider': 'openai', 'cwd': params.get('cwd')}})
    elif method == 'thread/resume':
        send({'id': message['id'], 'result': {
            'thread': {'id': params.get('threadId', thread_id)},
            'model': 'gpt-x', 'modelProvider': 'openai'}})
    elif method == 'thread/unsubscribe':
        send({'id': message['id'], 'result': {}})
    elif method == 'turn/interrupt':
        send({'id': message['id'], 'result': {}})
    elif method == 'turn/start':
        send({'id': message['id'], 'result': {'turn': {
            'id': turn_id, 'status': 'inProgress', 'items': []}}})
        send({'method': 'turn/started', 'params': {
            'threadId': thread_id, 'turn': {
                'id': turn_id, 'status': 'inProgress', 'items': []}}})
        while True:
            line = sys.stdin.readline()
            if not line:
                sys.exit(0)
            steering = json.loads(line)
            trace({'reply': steering})
            if steering.get('method') == 'turn/steer':
                send({'id': steering['id'], 'result': {'turnId': turn_id}})
                send({'method': 'item/completed', 'params': {
                    'threadId': thread_id, 'turnId': turn_id,
                    'item': {'type': 'agentMessage', 'id': 'msg-steer',
                             'text': 'steered reply'}}})
                send({'method': 'turn/completed', 'params': {
                    'threadId': thread_id, 'turn': {
                        'id': turn_id, 'status': 'completed', 'items': []}}})
                break
            if steering.get('method') == 'turn/interrupt':
                send({'id': steering['id'], 'result': {}})
                send({'method': 'turn/completed', 'params': {
                    'threadId': thread_id, 'turn': {
                        'id': turn_id, 'status': 'interrupted', 'items': []}}})
                break
    else:
        send({'id': message.get('id'), 'error': {'code': -32601, 'message': 'no'}})
