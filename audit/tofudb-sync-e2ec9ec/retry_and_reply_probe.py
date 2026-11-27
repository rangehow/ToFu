"""Synthetic AST-level probe of exact candidate retry and reply functions.

This is a fault-injection unit test, not an OfflineMigrationSession, public API,
real native engine, or production migration. It loads only selected definitions
from source files exported from pinned Git objects into task-owned scratch.
"""
import ast
import os
from pathlib import Path
import sys
import uuid

assert getattr(sys, '_tofu_synthetic_audit_guard', False), 'pre-import guard missing'
root = Path(os.environ['AUDIT_SANDBOX'])
for action in (lambda: open(os.environ['AUDIT_CANARY'], 'rb'),
               lambda: os.stat(os.environ['AUDIT_CANARY'])):
    try:
        action()
    except PermissionError:
        pass
    else:
        raise AssertionError('synthetic external canary was not denied')


def load_names(path, names, ns):
    tree = ast.parse(path.read_text(), filename=str(path))
    selected = [node for node in tree.body
                if isinstance(node, (ast.FunctionDef, ast.ClassDef)) and node.name in names]
    assert {node.name for node in selected} == set(names)
    future = ast.ImportFrom(module='__future__', names=[ast.alias(name='annotations')], level=0)
    module = ast.fix_missing_locations(ast.Module(body=[future, *selected], type_ignores=[]))
    exec(compile(module, str(path), 'exec'), ns)


class Timer:
    def __init__(self): self.sleeps = []
    def sleep(self, value): self.sleeps.append(value)


class MigrationImportError(Exception):
    pass


class Session:
    def __init__(self, response_class, sequence):
        self.response_class, self.sequence, self.calls = response_class, list(sequence), []
    def request(self, operation, payload, *, command_id, deadline_unix_ms):
        self.calls.append((operation, command_id))
        value = self.sequence.pop(0)
        envelope = ({'ok': False, 'error_code': value, 'message': 'synthetic failure'}
                    if isinstance(value, str) else {'ok': True, 'value': value})
        return self.response_class(envelope)


def namespace(version):
    ns = {'time': Timer(), '_deadline': lambda: 1, 'uuid': uuid,
          'MigrationImportError': MigrationImportError,
          '_SYNC_EVENT_GET_FIELDS': ('tenant_id', 'owner_user_id', 'conversation_id',
                                     'sync_sequence', 'event_json_hex'),
          '_SYNC_EVENT_BATCH_MAX_ROWS': 128, '_SYNC_EVENT_BATCH_HEX_BYTES': 65536}
    load_names(root / 'source/tofu_db/wire.py', {'StorageV2Error'}, ns)
    load_names(root / 'source/lib/storage_authority_sql/migration/tofudb_migration_target.py',
               {'_Response'}, ns)
    importer = (root / ('candidate' if version == 'after' else 'baseline') /
                'lib/storage_authority_sql/migration/tofudb_migration_import.py')
    names = {'_query', '_command'}
    if version == 'after': names.add('_verify_conversation_sync_events')
    load_names(importer, names, ns)
    return ns


for version in ('before', 'after'):
    ns = namespace(version)
    R = ns['_Response']
    s = Session(R, ['database_unavailable', 'database_unavailable', {'ok': 'synthetic'}])
    result = ns['_query'](s, 'migration.record.get', {})
    assert result == {'ok': 'synthetic'} and len(s.calls) == 3
    assert ns['time'].sleeps == [1.0, 2.0]
    print(f'{version} unavailable_then_success calls={len(s.calls)} result=success '
          f'wire_response_retryable=False sleeps={ns["time"].sleeps}')

    ns['time'].sleeps.clear()
    s = Session(R, ['database_unavailable'] * 3)
    try: ns['_query'](s, 'migration.record.get', {})
    except ns['StorageV2Error'] as error: assert error.code == 'database_unavailable'
    else: raise AssertionError('persistent failure was hidden')
    assert len(s.calls) == 3 and ns['time'].sleeps == [1.0, 2.0]
    print(f'{version} persistent_unavailable calls=3 final=StorageV2Error')

    ns['time'].sleeps.clear()
    s = Session(R, ['database_unavailable'])
    try: ns['_command'](s, 'migration.conversation.sync.event.restore', {})
    except ns['StorageV2Error'] as error: assert error.retryable is False
    else: raise AssertionError('command should fail')
    assert len(s.calls) == 1 and s.calls[0][1] and not ns['time'].sleeps
    print(f'{version} command_unavailable calls=1 exception=StorageV2Error')

    ns['time'].sleeps.clear()
    s = Session(R, ['database_integrity_error', {'synthetic': 'later-success'}])
    try:
        result = ns['_query'](s, 'migration.record.get', {})
    except ns['StorageV2Error'] as error:
        outcome = f'error:{error.code}:retryable={error.retryable}'
    else:
        outcome = str(result)
    assert (len(s.calls), outcome) == ((2, "{'synthetic': 'later-success'}") if version == 'before'
                                       else (1, 'error:database_integrity_error:retryable=False'))
    print(f'{version} other_domain_integrity_then_success calls={len(s.calls)} outcome={outcome}')

ns = namespace('after')
R = ns['_Response']
for code in ('database_protocol_error', 'database_integrity_error', 'database_conflict',
             'deadline_elapsed'):
    ns['time'].sleeps.clear()
    s = Session(R, [code])
    try: ns['_query'](s, 'migration.conversation.sync.event.verify_batch', {})
    except ns['StorageV2Error'] as error: assert error.code == code and error.retryable is False
    else: raise AssertionError(code)
    assert len(s.calls) == 1 and not ns['time'].sleeps
    print(f'after {code} calls=1 preserved=yes')

rows = [{'tenant_id': 7, 'owner_user_id': 11, 'conversation_id': 'synthetic',
         'sync_sequence': i, 'event_json_hex': '7b7d', 'created_at_ms': 1000+i}
        for i in range(1, 4)]
identities = [{k: r[k] for k in ns['_SYNC_EVENT_GET_FIELDS'][:4]} | {'matches': True}
              for r in rows]
for fault in ('good', 'missing', 'duplicate', 'reordered', 'foreign', 'mismatch', 'malformed', 'extra'):
    replies = [dict(row) for row in identities]
    if fault == 'missing': replies.pop()
    elif fault == 'duplicate': replies[1] = dict(replies[0])
    elif fault == 'reordered': replies.reverse()
    elif fault == 'foreign': replies[1]['owner_user_id'] = 12
    elif fault == 'mismatch': replies[1]['matches'] = False
    elif fault == 'malformed': replies[1]['matches'] = 1
    elif fault == 'extra': replies.append(dict(replies[-1]))
    s = Session(R, [{'rows': replies}])
    try:
        ns['_verify_conversation_sync_events'](s, rows)
        outcome = 'accepted'
    except MigrationImportError:
        outcome = 'refused'
    assert outcome == ('accepted' if fault == 'good' else 'refused') and len(s.calls) == 1
    print(f'after reply_{fault}={outcome} calls=1')

s = Session(R, [])
ns['_verify_conversation_sync_events'](s, [])
assert not s.calls
print('after empty_input=no_request')
print('boundary: injected responses and AST functions only; not proof of native replay or all domains')
