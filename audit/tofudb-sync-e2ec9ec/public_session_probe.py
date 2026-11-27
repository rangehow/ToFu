"""Exercise the pinned public OfflineMigrationSession on a synthetic authority.

Requires env -i, pre-import sitecustomize guard, a task-owned AUDIT_SANDBOX,
source and binary exported/built in that root, and an OS-level sandbox. This
never selects a live store and starts/kills only the child sessions it owns.
"""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import uuid

assert getattr(sys, '_tofu_synthetic_audit_guard', False)
root = Path(os.environ['AUDIT_SANDBOX'])
for action in (lambda: open(os.environ['AUDIT_CANARY'], 'rb'),
               lambda: os.stat(os.environ['AUDIT_CANARY'])):
    try:
        action()
    except PermissionError:
        pass
    else:
        raise AssertionError('external canary not blocked before product import')

from lib.storage_authority_sql.migration.tofudb_migration_target import OfflineMigrationSession
from tofu_db.wire import StorageV2Error
import lib

assert Path(lib.__file__).resolve().is_relative_to(root / 'source')
assert 'server_config.json' in sys._tofu_synthetic_audit_config_reads
print('lib source pinned to scratch; pre-import guard and synthetic config read established')

binary = root / 'target' / 'debug' / 'tofu-db'
work = Path(tempfile.mkdtemp(prefix='public-session-', dir=root / 'tmp'))
target = work / 'authority'
initialized = subprocess.run([str(binary), 'init', '--data-dir', str(target)],
                             check=True, capture_output=True, text=True, timeout=120)
authority = next(part.split('=', 1)[1] for part in initialized.stdout.split()
                 if part.startswith('authority_uuid='))
uuid.UUID(authority)


def row(sequence, *, clock=None):
    event = {'conversationId': 'synthetic', 'syncSeq': sequence,
             'occurredAt': 1000 + sequence, 'payload': {'text': 'synthetic'}}
    return {'tenant_id': 7, 'owner_user_id': 11, 'conversation_id': 'synthetic',
            'sync_sequence': sequence, 'change_type': 'message.append',
            'created_at_ms': 1000 + sequence if clock is None else clock,
            'event_json_hex': json.dumps(event, separators=(',', ':')).encode().hex()}


def identity(document):
    return {k: document[k] for k in ('tenant_id', 'owner_user_id', 'conversation_id', 'sync_sequence')}


def expected_row(document):
    return {k: document[k] for k in (*identity(document), 'event_json_hex', 'created_at_ms')}


def request(session, op, payload, *, command=False):
    response = session.request(op, payload,
                               command_id=uuid.uuid4().hex if command else None,
                               deadline_unix_ms=int(time.time() * 1000) + 120000)
    response.raise_for_error()
    return response.json()


op = 'migration.conversation.sync.event.'
documents = [row(i) for i in (1, 2, 3)]
with OfflineMigrationSession(binary, target, authority, owner_id=11, tenant_id=7,
                             timeout=120) as session:
    inserted = request(session, op + 'restore_batch', {'rows': documents}, command=True)
    assert inserted == {'inserted': [True, True, True]}
    got = [request(session, op + 'get', identity(doc)) for doc in documents]
    for doc, observed in zip(documents, got):
        assert observed == identity(doc) | {'event_json_hex': doc['event_json_hex']}
    expected = [expected_row(doc) for doc in documents]
    result = request(session, op + 'verify_batch', {'rows': expected})
    assert result['rows'] == [identity(doc) | {'matches': True} for doc in documents]
    print('public API: 3/3 byte-exact get + native batch match, preserving order')

    mixed = [expected[2], expected[0], expected[0]]
    mixed_result = request(session, op + 'verify_batch', {'rows': mixed})
    assert mixed_result['rows'] == [identity(documents[i]) | {'matches': True} for i in (2, 0, 0)]
    print('public API: reordered and duplicate requests echoed in request order')

    wrong_body = dict(expected[0], event_json_hex='7b7d')
    wrong_clock = dict(expected[1], created_at_ms=expected[1]['created_at_ms'] + 1)
    missing = expected_row(row(999))
    outcomes = request(session, op + 'verify_batch', {'rows': [wrong_body, wrong_clock, missing]})
    assert [r['matches'] for r in outcomes['rows']] == [False, False, False]
    print('public API: changed bytes, physical clock and missing row each returned false')

    for label, items in (('empty', []), ('malformed', [dict(expected[0], event_json_hex='zz')]),
                         ('foreign', [dict(expected[0], owner_user_id=12)])):
        try:
            request(session, op + 'verify_batch', {'rows': items})
        except StorageV2Error as error:
            assert error.code == 'database_protocol_error'
            print(f'public API: {label} rejected as {error.code}')
        else:
            raise AssertionError(f'{label} unexpectedly accepted')

    try:
        request(session, op + 'restore_batch', {'rows': [row(4), row(1, clock=9999)]}, command=True)
    except StorageV2Error as error:
        assert error.code == 'database_conflict'
    else:
        raise AssertionError('changed clock must conflict')
    assert request(session, op + 'get', identity(row(4))) is None
    print('public API: mid-batch clock conflict rolls back earlier row')

with OfflineMigrationSession(binary, target, authority, owner_id=11, tenant_id=7,
                             timeout=120) as session:
    result = request(session, op + 'verify_batch', {'rows': [expected_row(d) for d in documents]})
    assert [r['matches'] for r in result['rows']] == [True, True, True]
    assert request(session, op + 'get', identity(row(4))) is None
    print('public API: own child close/reopen preserves committed rows and rollback')

print('limits: no importer checkpoint interruption; no physical mutation via this API; '
      'not a production migration or crash/power-loss certification')
