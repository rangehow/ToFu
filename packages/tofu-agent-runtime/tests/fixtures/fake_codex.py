#!/usr/bin/env python3
import json, os, select, sys

trace_path = os.environ['FAKE_CODEX_TRACE']
mode = os.environ.get('FAKE_CODEX_MODE', 'ok')
thread_id = 'thread-1'
turn_id = 'turn-1'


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


for line in sys.stdin:
    try:
        message = json.loads(line)
    except ValueError:
        continue
    method = message.get('method')
    if method is None:
        trace({'reply': message})
        continue
    params = message.get('params') or {}
    trace({'method': method, 'params': params})
    if method == 'initialize':
        send({'id': message['id'], 'result': {
            'codexHome': os.environ.get('CODEX_HOME', ''),
            'platformFamily': 'unix'}})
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
    elif method == 'thread/read':
        if params.get('threadId') == 'missing-thread':
            send({'id': message['id'],
                  'error': {'code': -32600, 'message': 'thread not found'}})
        else:
            send({'id': message['id'], 'result': {
                'thread': {'id': params.get('threadId', thread_id),
                           'cwd': params.get('cwd', '')}}})
    elif method == 'thread/list':
        send({'id': message['id'], 'result': {
            'data': [{'id': thread_id, 'cwd': params.get('cwd', ''),
                      'preview': 'fake thread'}]}})
    elif method == 'thread/resume':
        send({'id': message['id'], 'result': {
            'thread': {'id': params.get('threadId', thread_id)},
            'model': 'gpt-x', 'modelProvider': 'openai'}})
    elif method == 'thread/fork':
        send({'id': message['id'], 'result': {
            'thread': {'id': 'thread-fork'},
            'model': 'gpt-x', 'modelProvider': 'openai'}})
    elif method == 'thread/compact/start':
        send({'id': message['id'], 'result': {'compacted': True}})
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
        send({'id': 900, 'method': 'item/commandExecution/requestApproval',
              'params': {'threadId': thread_id, 'turnId': turn_id,
                         'itemId': 'cmd-1', 'startedAtMs': 1}})
        await_reply(900)
        if mode == 'fail':
            send({'method': 'error', 'params': {
                'threadId': thread_id, 'turnId': turn_id, 'willRetry': False,
                'error': {'message': 'limit reached',
                          'codexErrorInfo': {'usageLimitExceeded': {}}}}})
            send({'method': 'turn/completed', 'params': {
                'threadId': thread_id, 'turn': {
                    'id': turn_id, 'status': 'failed', 'items': [],
                    'error': {'message': 'limit reached'}}}})
        else:
            send({'method': 'item/started', 'params': {
                'threadId': thread_id, 'turnId': turn_id,
                'startedAtMs': 1, 'item': {
                    'type': 'commandExecution', 'id': 'cmd-1',
                    'status': 'inProgress', 'command': 'echo secret',
                    'exitCode': None, 'durationMs': None}}})
            send({'method': 'item/completed', 'params': {
                'threadId': thread_id, 'turnId': turn_id,
                'item': {'type': 'agentMessage', 'id': 'msg-1',
                         'text': 'fake reply'}}})
            send({'method': 'thread/tokenUsage/updated', 'params': {
                'threadId': thread_id, 'turnId': turn_id,
                'tokenUsage': {
                    'last': {'inputTokens': 10, 'outputTokens': 5,
                             'totalTokens': 15, 'cachedInputTokens': 2,
                             'reasoningOutputTokens': 1},
                    'total': {'inputTokens': 30, 'outputTokens': 5,
                              'totalTokens': 35, 'cachedInputTokens': 2,
                              'reasoningOutputTokens': 1}}}})
            send({'method': 'turn/completed', 'params': {
                'threadId': thread_id, 'turn': {
                    'id': turn_id, 'status': 'completed', 'items': []}}})
