"""Lossless, inactive archives of explicitly retired SQLite domain rows.

Table specs, metadata validation, catalog framing, and canonical archive
document construction run in pure Rust (`packages/tofu-storage-ops`).
"""

from __future__ import annotations

import hashlib
import json
from typing import Any

from lib.storage._ops_rust_bridge import call as _ops_call
from lib.storage.tofudb_migration.tofudb_migration_metadata import TABLE as METADATA_TABLE

NAMESPACE = 'migration.retired_sqlite.v1'
MAX_ARCHIVE_ROWS = 50_000
MAX_ARCHIVE_BYTES = 512 * 1024 * 1024


def __getattr__(name: str) -> Any:
    if name == 'TABLES':
        val = _ops_call('migration.retired.tables')
        globals()['TABLES'] = val
        return val
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


def _tables() -> list[dict[str, Any]]:
    return globals()['TABLES'] if 'TABLES' in globals() else __getattr__('TABLES')


def _cell(value: Any) -> list[Any]:
    if value is None:
        return ['null']
    if type(value) is int:
        return ['integer', str(value)]
    if type(value) is float:
        return ['real', value.hex()]
    if isinstance(value, str):
        return ['text', value]
    if isinstance(value, bytes):
        return ['blob', value.hex()]
    raise ValueError('unsupported retired SQLite cell')


def _value(cell: list[Any]) -> Any:
    if cell == ['null']:
        return None
    if not isinstance(cell, list) or len(cell) != 2 or not isinstance(cell[1], str):
        raise ValueError('invalid retired SQLite cell')
    kind, val = cell
    if kind == 'integer':
        return int(val)
    if kind == 'real':
        return float.fromhex(val)
    if kind == 'text':
        return val
    if kind == 'blob':
        return bytes.fromhex(val)
    raise ValueError('invalid retired SQLite cell type')


def _document(table, row):
    from lib.storage.tofudb_migration import tofudb_migration_import as m
    from lib.storage.tofudb_migration.sql_schema import SCHEMA_VERSION

    payload: dict[str, Any] = {
        'table_name': table['name'], 'columns': table['columns'], 'keys': table['keys'],
        'identity_cells': [_cell(row[k]) for k in table['keys']],
        'cells': [_cell(row[c]) for c in table['columns']],
        'namespace': NAMESPACE,
    }
    if table['name'] == METADATA_TABLE['name']:
        payload.update(meta_key=row['meta_key'], meta_value=row['meta_value'], schema_version=SCHEMA_VERSION)
    return m._imp_call('migration.retired.document', payload)


def preflight(source):
    from lib.storage.tofudb_migration import tofudb_migration_import as m

    count = total_bytes = 0
    for table in _tables():
        if table['name'] not in source.tables:
            continue
        if set(source.table_columns(table['name'])) != set(table['columns']):
            raise m.MigrationImportError('retired source schema has unarchived columns')
        rows = source.rows(table['name'], table['columns'], table['keys'])
        try:
            for row in rows:
                count += 1
                if count > MAX_ARCHIVE_ROWS:
                    raise m.MigrationImportError('retired source archive row budget exceeded')
                doc_bytes = len(m._canonical(_document(table, row)))
                total_bytes += doc_bytes
                if doc_bytes > 2 * 1024 * 1024:
                    raise m.MigrationImportError('retired source archive document budget exceeded')
                if total_bytes > MAX_ARCHIVE_BYTES:
                    raise m.MigrationImportError('retired source archive byte budget exceeded')
        finally:
            rows.close()


def _catalog(source, session, selected_table):
    from lib.storage.tofudb_migration import tofudb_migration_import as m

    table_by_name = {t['name']: t for t in _tables()}
    seen = archived = 0
    for identity in m._iter_record_catalog(session, 'retired archive'):
        if identity['namespace'] != NAMESPACE:
            continue
        archived += 1
        if archived > MAX_ARCHIVE_ROWS:
            raise m.MigrationImportError('retired target archive row budget exceeded')
        name = identity['key'].split(':', 1)[0]
        if name not in table_by_name:
            raise m.MigrationImportError('retired target contains an unknown source table')
        if name != selected_table:
            continue
        table = table_by_name[name]
        observed = m._query(session, 'migration.record.get', identity)
        if not isinstance(observed, dict) or not isinstance(observed.get('value_json'), str):
            raise m.MigrationImportError('retired target archive document is missing')
        try:
            payload = json.loads(observed['value_json'])
        except ValueError:
            raise m.MigrationImportError('retired target archive document is malformed') from None
        if not isinstance(payload, dict):
            raise m.MigrationImportError('retired target archive document is malformed')
        if (payload.get('columns') != table['columns']
                or payload.get('primaryKeyColumns') != table['keys']
                or len(payload.get('cells', [])) != len(table['columns'])):
            raise m.MigrationImportError('retired target source schema differs')
        try:
            row = dict(zip(table['columns'], map(_value, payload['cells'])))
        except (ValueError, TypeError):
            raise m.MigrationImportError('retired target archive cells are malformed') from None
        src_row = source.point(name, table['columns'], table['keys'], [row[k] for k in table['keys']]) if name in source.tables else None
        if src_row is None or _document(table, src_row) != observed:
            raise m.MigrationImportError('retired archive source and target differ')
        seen += 1
    return seen


def import_retired(source, session, checkpoint, *, batch_rows, after_verified_prefix):
    from lib.storage.tofudb_migration import tofudb_migration_import as m

    for table in _tables():
        domain = 'retired.' + table['name']
        progress = m._resume_or_empty(checkpoint, domain)
        _catalog(source, session, table['name'])
        digest = hashlib.sha256(domain.encode()).hexdigest()
        if progress and progress['rows'] == 0 and progress['sha256'] != digest:
            raise m.MigrationImportError('retired archive checkpoint differs')
        count, last = 0, []
        rows = source.rows(table['name'], table['columns'], table['keys'], batch_rows=batch_rows) if table['name'] in source.tables else ()
        try:
            for row in rows:
                doc = _document(table, row)
                if not progress or count >= progress['rows']:
                    m._command(session, 'migration.record.restore', doc)
                m._verify_record(doc, session)
                count += 1
                digest = m._record_chain(digest, doc)
                last = list(m._pk(table, row))
                if progress and count == progress['rows'] and (digest != progress['sha256'] or (not progress['complete'] and last != progress['cursor'])):
                    raise m.MigrationImportError('retired archive checkpoint differs')
                if count % batch_rows == 0 and (not progress or count > progress['rows']):
                    m._publish(checkpoint, domain, cursor=last, rows=count, digest=digest, complete=False, after_verified_prefix=after_verified_prefix)
        finally:
            if hasattr(rows, 'close'):
                rows.close()
        if progress and (count < progress['rows'] or (progress['complete'] and (count != progress['rows'] or digest != progress['sha256']))):
            raise m.MigrationImportError('retired archive checkpoint differs')
        if _catalog(source, session, table['name']) != count:
            raise m.MigrationImportError('retired archive catalog count differs')
        m._publish(checkpoint, domain, cursor=last, rows=count, digest=digest, complete=True, after_verified_prefix=after_verified_prefix)
