"""Offline recoverable-trash import, before any active-domain verification.

Catalog page validation, header/Turn normalization, and digest chains execute
in pure Rust (`packages/tofu-storage-ops`).
"""
from __future__ import annotations

import hashlib

from lib.storage.generated_tofudb_migration import MAX_MIGRATION_TRASH_TURNS
from lib.storage.tofudb_migration import tofudb_migration_import as m
from lib.storage.tofudb_migration.tofudb_migration_transcript import frozen_snapshot


def _header_table():
    table = m._plan_table('trash', 'storage_conversation_trash')
    return {**table, 'columns': [c for c in table['columns'] if c != 'messages_json']}


def _turn_table():
    return m._plan_table('trash', 'storage_conversation_trash_turns')


def _turns(source, conversation_id, owner):
    table = _turn_table()
    if table['name'] not in source.tables:
        return
    for count, row in enumerate(m.turn_payload.rows(source, table, key_prefix=(conversation_id, owner), batch_rows=64), 1):
        if count > MAX_MIGRATION_TRASH_TURNS:
            raise m.MigrationImportError('trash source exceeds the Turn budget')
        doc = m._turn_document({**row, 'presentation_id': '', 'current_attempt_id': None})
        if doc['status'] in {'pending', 'running'}:
            raise m.MigrationImportError('trash source contains a live Turn')
        yield doc


def _snapshot(source, row):
    header_row = {**row, 'id': row['conversation_id']}
    doc = {
        'header': m._conversation_document(header_row),
        'deleted_at_ms': m._nonneg_int(row['deleted_at_ms']),
        'msg_count': m._nonneg_int(row['msg_count']),
        'turn_count': 0, 'frozen': frozen_snapshot(source, header_row, trashed=True),
    }
    if not 0 < doc['deleted_at_ms'] < 2**64 or doc['msg_count'] >= 2**64:
        raise m.MigrationImportError('trash source timestamp or count is invalid')
    chain = hashlib.sha256(b'tofu-db.trash-turns.v1').hexdigest()
    for turn in _turns(source, row['conversation_id'], row['user_id']):
        chain = m._record_chain(chain, m._turn_restore_payload(turn))
        doc['turn_count'] += 1
    return doc, m._record_chain(chain, doc)


def _verify(source, session, document):
    identity = document['header']['id']
    obs = m._query(session, 'migration.trash.get', {'conversation_id': identity})
    if (not isinstance(obs, dict) or obs.get('complete') is not True
            or obs.get('deleted_at_ms') != document['deleted_at_ms']
            or obs.get('turn_count') != document['turn_count']
            or obs.get('frozen') != document['frozen']
            or not isinstance(obs.get('header'), dict)
            or obs['header'].get('msg_count') != document['msg_count']
            or m._conversation_from_target({'id': identity, 'metadata': obs['header']}) != document['header']):
        raise m.MigrationImportError('trash source and pinned target headers differ')
    for turn in _turns(source, identity, session.owner_id):
        lookup = {'conversation_id': identity, 'id': turn['turn_id']}
        payload = m._turn_restore_payload(turn)
        large = m.turn_payload.is_large(m.turn_payload.encoded_snapshot(payload))
        actual = m.turn_payload.read(session, {**lookup, 'trash': True}) if large else m._query(session, 'migration.trash.turn.get', lookup)
        if actual != payload:
            raise m.MigrationImportError('trash source and pinned target Turns differ')
    table, cursor, seen = _turn_table(), None, set()
    while True:
        page = m._query(session, 'migration.trash.turn.scan', {'conversation_id': identity, 'cursor': cursor})
        res = m._imp_call('migration.import.validate_trash_page', {'kind': 'turn', 'page': page, 'cursor': cursor})
        for tid in res['ids']:
            if tid in seen:
                raise m.MigrationImportError('invalid trash Turn catalog identity')
            seen.add(tid)
            if len(seen) > document['turn_count'] or m.turn_payload.point(source, table, (identity, session.owner_id, tid)) is None:
                raise m.MigrationImportError('extra pinned trash Turn')
        cursor = res['next_cursor']
        if cursor is None:
            break
    if len(seen) != document['turn_count']:
        raise m.MigrationImportError('trash Turn catalog is incomplete')


def _catalog(source, session, expected_count=None):
    table, cursor, prev_hex, count = _header_table(), None, '', 0
    while True:
        page = m._query(session, 'migration.trash.scan', {'cursor': cursor})
        res = m._imp_call('migration.import.validate_trash_page', {
            'kind': 'trash', 'page': page, 'cursor': cursor,
            'expect_complete': expected_count is not None, 'previous_hex': prev_hex,
        })
        prev_hex = res['previous_hex']
        pending = res['pending_conversation_id']
        if pending is not None and (
            table['name'] not in source.tables
            or source.point(table['name'], table['keys'], table['keys'], (pending, session.owner_id)) is None
        ):
            raise m.MigrationImportError('pending trash has no source or remains at completion')
        for identity in res['ids']:
            count += 1
            row = source.point(table['name'], table['columns'], table['keys'], (identity, session.owner_id)) if table['name'] in source.tables else None
            if row is None:
                raise m.MigrationImportError('target contains extra trash')
            _verify(source, session, _snapshot(source, row)[0])
        cursor = res['next_cursor']
        if cursor is None:
            break
    if expected_count is not None and count != expected_count:
        raise m.MigrationImportError('trash source and target catalogs differ')


def _verify_prefix(source, session, until=None, complete=False):
    count, digest = 0, hashlib.sha256(b'tofu-db.trash-domain.v1').hexdigest()
    for row in m._scan(source, _header_table(), until=until, complete=complete):
        doc, source_digest = _snapshot(source, row)
        _verify(source, session, doc)
        digest = m._record_chain(digest, {'source': source_digest})
        count += 1
    if complete:
        _catalog(source, session, count)
    return count, digest


def import_trash(source, session, checkpoint, *, batch_rows, after_verified_prefix):
    table, turns = _header_table(), _turn_table()
    for row in m._scan(source, table):
        if row['user_id'] != session.owner_id:
            raise m.MigrationImportError('trash source owner is outside the operator scope')
        if 'storage_conversations' in source.tables and source.point('storage_conversations', ['id'], ['id', 'user_id'], (row['conversation_id'], row['user_id'])) is not None:
            raise m.MigrationImportError('trash source identity is also active')
    if turns['name'] in source.tables:
        for row in source.rows(turns['name'], turns['keys'], turns['keys'], batch_rows=64):
            if row['user_id'] != session.owner_id or table['name'] not in source.tables or source.point(table['name'], table['keys'], table['keys'], (row['conversation_id'], row['user_id'])) is None:
                raise m.MigrationImportError('trash Turn source owner or parent is missing')
            if 'storage_conversation_turns' in source.tables and source.point('storage_conversation_turns', ['turn_id'], ['turn_id'], (row['turn_id'],)) is not None:
                raise m.MigrationImportError('trash Turn source identity is also active')
    progress = m._resume_or_empty(checkpoint, 'trash')
    after = None
    if progress is not None:
        count, digest = _verify_prefix(source, session, None if progress['complete'] else progress['cursor'], progress['complete'])
        if count != progress['rows'] or digest != progress['sha256']:
            raise m.MigrationImportError('resumed trash target differs from progress')
        if progress['complete']:
            return
        after = progress['cursor']
    _catalog(source, session)
    last, pending = after or [], 0
    rows = source.rows(table['name'], table['columns'], table['keys'], after=after, batch_rows=batch_rows) if table['name'] in source.tables else ()
    for row in rows:
        doc, _ = _snapshot(source, row)
        if m._command(session, 'migration.trash.begin', doc).get('complete') is not True:
            for turn in _turns(source, row['conversation_id'], row['user_id']):
                m._replay_turn(session, turn)
            m._replay_frozen_transcript(source, session, doc['frozen'], trashed=True)
            m._command(session, 'migration.trash.finish', {'conversation_id': row['conversation_id']})
        _verify(source, session, doc)
        last, pending = list(m._pk(table, row)), pending + 1
        if pending >= batch_rows:
            count, digest = _verify_prefix(source, session, last)
            m._publish(checkpoint, 'trash', cursor=last, rows=count, digest=digest, complete=False, after_verified_prefix=after_verified_prefix)
            pending = 0
    count, digest = _verify_prefix(source, session, complete=True)
    m._publish(checkpoint, 'trash', cursor=last, rows=count, digest=digest, complete=True, after_verified_prefix=after_verified_prefix)
