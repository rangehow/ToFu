"""Synthetic commit/checkpoint interruption probe of pinned source functions.

Uses the actual public OfflineMigrationSession, a freshly built native binary,
AST-extracted candidate domain/checkpoint/durability functions, and a synthetic
in-memory source. This is not the full import_sqlite_authority entry point and
is not abrupt-process, power-loss or real-source migration evidence.
"""
import ast
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile
import time
from uuid import UUID, uuid4
import uuid

assert getattr(sys, '_tofu_synthetic_audit_guard', False)
root = Path(os.environ['AUDIT_SANDBOX'])
for action in (lambda: open(os.environ['AUDIT_CANARY'], 'rb'),
               lambda: os.stat(os.environ['AUDIT_CANARY'])):
    try: action()
    except PermissionError: pass
    else: raise AssertionError('guard did not deny synthetic external canary')

from lib.storage_authority_sql.migration.tofudb_migration_target import OfflineMigrationSession
from lib.storage_authority_sql.migration import generated_tofudb_migration as generated
from tofu_db.wire import StorageV2Error
import lib
assert Path(lib.__file__).resolve().is_relative_to(root / 'source')
assert 'server_config.json' in sys._tofu_synthetic_audit_config_reads


def load(path, names, ns):
    tree = ast.parse(path.read_text(), filename=str(path))
    picked = [x for x in tree.body if isinstance(x, (ast.ClassDef, ast.FunctionDef)) and x.name in names]
    assert {x.name for x in picked} == set(names)
    future = ast.ImportFrom(module='__future__', names=[ast.alias(name='annotations')], level=0)
    module = ast.fix_missing_locations(ast.Module(body=[future, *picked], type_ignores=[]))
    exec(compile(module, str(path), 'exec'), ns)


folder = root / 'source/lib/storage_authority_sql/migration'
cpns = {'__name__': '__main__', 'dataclass': dataclass, 'hashlib': hashlib, 'json': json,
        'os': os, 'Path': Path, 're': re, 'stat': stat, 'UUID': UUID}
for name in ('CHECKPOINT_FORMAT', 'MAX_CHECKPOINT_BYTES', 'MAX_CURSOR_BYTES', 'MAX_DOMAINS', 'MAX_KEY_COLUMNS'):
    cpns[name] = getattr(generated, name)
load(root / 'source/lib/storage_authority_sql/durability.py',
     {'write_json_durable', 'fsync_directory'}, cpns)
load(folder / 'tofudb_migration_checkpoint.py',
     {'MigrationCheckpointError', '_canonical', '_digest', '_count', '_cursor',
      'MigrationBinding', '_unique_object', '_regular', 'MigrationCheckpoint'}, cpns)


class MigrationImportError(ValueError): pass


def fake_scan(source, table, *, until=None, complete=True):
    for doc in source.documents:
        if not complete and until is not None and doc['sync_sequence'] > until[0]:
            break
        yield doc


ns = {'__name__': '__main__', 'hashlib': hashlib, 'json': json, 'os': os, 'time': time,
      'uuid': uuid, 'StorageV2Error': StorageV2Error, 'MigrationImportError': MigrationImportError,
      'MigrationCheckpointError': cpns['MigrationCheckpointError'],
      '_deadline': lambda: int(time.time() * 1000) + 120000,
      '_DIGEST_KEY_TABLES': set(), '_scan': fake_scan,
      'OPERATOR_SESSION': generated.OPERATOR_SESSION,
      '_SYNC_EVENT_GET_FIELDS': ('tenant_id', 'owner_user_id', 'conversation_id',
                                 'sync_sequence', 'event_json_hex'),
      '_SYNC_EVENT_BATCH_MAX_ROWS': 128,
      '_SYNC_EVENT_BATCH_HEX_BYTES': generated.OPERATOR_SESSION['maximumFrameBytes'] // 256}
load(folder / 'tofudb_migration_import.py',
     {'_canonical', '_query', '_command', '_pk', '_record_chain', '_publish', '_resume_or_empty',
      '_verify_conversation_sync_events', '_import_document_domain'}, ns)


def doc(i):
    event = {'conversationId': 'synthetic-checkpoint', 'syncSeq': i,
             'occurredAt': 1000 + i, 'payload': {'text': 'synthetic'}}
    return {'tenant_id': 7, 'owner_user_id': 11, 'conversation_id': 'synthetic-checkpoint',
            'sync_sequence': i, 'change_type': 'message.append', 'created_at_ms': 1000 + i,
            'event_json_hex': json.dumps(event, separators=(',', ':')).encode().hex()}


class Source:
    tables = {'synthetic_events'}
    documents = [doc(i) for i in range(1, 6)]
    def rows(self, name, columns, keys, *, after=None, batch_rows=1):
        return iter(x for x in self.documents if after is None or x['sync_sequence'] > after[0])
    def point(self, name, columns, keys, key):
        return next((x for x in self.documents if x['sync_sequence'] == key[0]), None)


class CrashAfterVerifiedPrefix(Exception): pass
binary = root / 'target/debug/tofu-db'
work = Path(tempfile.mkdtemp(prefix='checkpoint-', dir=root / 'tmp'))
target = work / 'authority'
r = subprocess.run([str(binary), 'init', '--data-dir', str(target)],
                   check=True, capture_output=True, text=True, timeout=120)
authority = next(x.split('=', 1)[1] for x in r.stdout.split() if x.startswith('authority_uuid='))
binding = cpns['MigrationBinding']('a' * 64, 1, authority, 'b' * 64)
Checkpoint = cpns['MigrationCheckpoint']
operation = 'migration.conversation.sync.event.'
table = {'name': 'synthetic_events', 'columns': list(Source.documents[0]), 'keys': ['sync_sequence']}
identity = lambda d: {k: d[k] for k in ns['_SYNC_EVENT_GET_FIELDS'][:4]}


def run(session, checkpoint, *, fault=False, crash=None):
    def verify(rows):
        values = [dict(x) for x in rows]
        if fault and values: values[1]['created_at_ms'] += 1
        ns['_verify_conversation_sync_events'](session, values)
    return ns['_import_document_domain'](
        Source(), session, checkpoint, 'conversation_sync_events', batch_rows=2,
        after_verified_prefix=crash, table=table, build_document=lambda row: dict(row),
        restore_operation=operation + 'restore', get_operation=operation + 'get',
        get_identity=identity, scan_operation=operation + 'scan', cursor_label='sync-events:',
        identity_of_row=lambda row: row, point_key=lambda row: (row['sync_sequence'],),
        chain_seed='synthetic-audit-chain', scan_payload_extra={'tenant_id': 7, 'owner_user_id': 11},
        verify_documents=verify,
        restore_batch=lambda batch: ns['_command'](session, operation + 'restore_batch',
                                                      {'rows': [d for _, d in batch]}))


def get(session, i):
    return ns['_query'](session, operation + 'get', identity(doc(i)))


# The historical skip setting must not bypass this domain's batch verifier.
os.environ['TOFU_MIGRATION_SKIP_ROW_VERIFY'] = '1'
with Checkpoint(work / 'progress.json', binding) as checkpoint:
    with OfflineMigrationSession(binary, target, authority, owner_id=11, tenant_id=7, timeout=120) as session:
        try: run(session, checkpoint, fault=True)
        except MigrationImportError: pass
        else: raise AssertionError('bad batch verification unexpectedly passed')
        assert checkpoint.domain('conversation_sync_events') is None
        assert all(get(session, i) is not None for i in range(1, 6))
        print('skip-mode commit-before-verify: 5 committed, bad verification refused, checkpoint absent')


def crash(domain, entry):
    if domain == 'conversation_sync_events' and entry['rows'] == 2 and not entry['complete']:
        raise CrashAfterVerifiedPrefix()


with Checkpoint(work / 'progress.json', binding) as checkpoint:
    with OfflineMigrationSession(binary, target, authority, owner_id=11, tenant_id=7, timeout=120) as session:
        try: run(session, checkpoint, crash=crash)
        except CrashAfterVerifiedPrefix: pass
        else: raise AssertionError('injected checkpoint interruption did not fire')
        entry = checkpoint.domain('conversation_sync_events')
        assert entry['rows'] == 2 and entry['cursor'] == [2] and not entry['complete']
        assert all(get(session, i) is not None for i in range(1, 6))
        print('after-verified-prefix: 5 committed, checkpoint rows=2 cursor=2; interrupted')

with Checkpoint(work / 'progress.json', binding) as checkpoint:
    with OfflineMigrationSession(binary, target, authority, owner_id=11, tenant_id=7, timeout=120) as session:
        run(session, checkpoint)
        entry = checkpoint.domain('conversation_sync_events')
        assert entry['rows'] == 5 and entry['cursor'] == [] and entry['complete']
        assert all(get(session, i) is not None for i in range(1, 6))
        print('reopen/reverify/idempotent replay: checkpoint complete rows=5')
print('scope: actual native child + extracted domain/checkpoint functions + in-memory source; '
      'no real SQLite importer, SIGKILL or power-loss test')
