"""Bounded, lossless chunk archives of explicitly retired conversation/task rows.

Table specs, archive key/manifest/part framing, catalog framing, and manifest
budget enforcement run in pure Rust (`packages/tofu-storage-ops`).
"""

from __future__ import annotations

from contextlib import closing
import hashlib
import json
from typing import Any

from lib.storage._ops_rust_bridge import call as _ops_call
from lib.storage.generated_tofudb_migration import MAX_SOURCE_CHUNK_BYTES
from lib.storage.generated_tofudb_migration import RETIRED_LARGE_ARCHIVE as LIMITS
from lib.storage.tofudb_migration.tofudb_migration_retired import _cell, _value

NAMESPACE = 'migration.retired_sqlite_parts.v1'


def __getattr__(name: str) -> Any:
    if name == 'TABLES':
        val = _ops_call('migration.retired_large.tables')
        globals()['TABLES'] = val
        return val
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


def _tables() -> list[dict[str, Any]]:
    return globals()['TABLES'] if 'TABLES' in globals() else __getattr__('TABLES')


def _m():
    from lib.storage.tofudb_migration import tofudb_migration_import
    return tofudb_migration_import


def _key(table, key):
    return _m()._imp_call('migration.retired_large.key', {
        'table_name': table['name'], 'key_cells': [_cell(v) for v in key],
    })


def _root(table, key, cells):
    return _m()._imp_call('migration.retired_large.root', {
        'table_name': table['name'], 'columns': table['columns'], 'keys': table['keys'],
        'key': list(key), 'key_cells': [_cell(v) for v in key], 'cells': cells,
        'namespace': NAMESPACE, 'maximum_root_bytes': LIMITS['maximumRootBytes'],
    })


def _part(table, key, column, index, data):
    return _m()._imp_call('migration.retired_large.part', {
        'table_name': table['name'], 'key_cells': [_cell(v) for v in key],
        'column': column, 'index': index, 'data_hex': data.hex(), 'namespace': NAMESPACE,
    })


def _describe(source, table, key, *, hashes=True):
    cells, raw_bytes, parts = [], 0, 0
    for column, meta in zip(table['columns'], source.cell_metadata(table['name'], table['columns'], table['keys'], key)):
        kind = meta['type']
        if kind not in ('text', 'blob'):
            cell = _cell(meta['value'])
            raw_bytes += len(_m()._canonical(cell))
            cells.append(cell)
            continue
        size = meta['bytes']
        raw_bytes += size
        if raw_bytes > LIMITS['maximumRowBytes']:
            raise _m().MigrationImportError('retired large archive row budget exceeded')
        if size <= LIMITS['inlineCellBytes']:
            value = source.blob_slice(table['name'], column, table['keys'], key, offset=0, size=size, maximum_bytes=LIMITS['maximumRowBytes'])
            cells.append([kind + '-hex', value.hex()])
        else:
            count = (size + MAX_SOURCE_CHUNK_BYTES - 1) // MAX_SOURCE_CHUNK_BYTES
            parts += count
            digest = hashlib.sha256()
            if hashes:
                with closing(source.blob_chunks(table['name'], column, table['keys'], key, maximum_bytes=LIMITS['maximumRowBytes'])) as chunks:
                    for chunk in chunks:
                        digest.update(chunk)
            cells.append([kind + '-parts', size, digest.hexdigest(), count])
    if raw_bytes > LIMITS['maximumRowBytes']:
        raise _m().MigrationImportError('retired large archive row budget exceeded')
    return cells, raw_bytes, parts


def source_rows(source, table, *, batch_rows=128):
    if table['name'] not in source.tables:
        return
    with closing(source.rows(table['name'], table['keys'], table['keys'], batch_rows=batch_rows)) as rows:
        for row in rows:
            key = tuple(row[f] for f in table['keys'])
            yield {**row, '_archive_snapshot': _root(table, key, _describe(source, table, key)[0])}


def preflight(source):
    count = estimated_bytes = records = 0
    for table in _tables():
        if table['name'] not in source.tables:
            continue
        if set(source.table_columns(table['name'])) != set(table['columns']):
            raise _m().MigrationImportError('retired large source has unarchived columns')
        with closing(source.rows(table['name'], table['keys'], table['keys'])) as rows:
            for row in rows:
                key = tuple(row[f] for f in table['keys'])
                cells, raw, parts = _describe(source, table, key, hashes=False)
                _root(table, key, cells)
                count, records, estimated_bytes = count + 1, records + parts + 1, estimated_bytes + 2 * raw + 65536 + parts * 32768
                if count > LIMITS['maximumSourceRows'] or records > LIMITS['maximumTargetRecords'] or estimated_bytes > LIMITS['maximumEncodedBytes']:
                    raise _m().MigrationImportError('retired large archive aggregate budget exceeded')


def _parts(source, table, key, root):
    for column, cell in enumerate(json.loads(root['value_json'])['cells']):
        if cell[0] not in ('text-parts', 'blob-parts'):
            continue
        with closing(source.blob_chunks(table['name'], table['columns'][column], table['keys'], key, maximum_bytes=LIMITS['maximumRowBytes'])) as chunks:
            for index, chunk in enumerate(chunks):
                yield _part(table, key, column, index, chunk)


def _verify_root(source, session, table, key, root):
    _m()._verify_record(root, session)
    for part in _parts(source, table, key, root):
        _m()._verify_record(part, session)


def _catalog(source, session, selected):
    m = _m()
    by_name = {t['name']: t for t in _tables()}
    rows_seen = archive_records = 0
    for identity in m._iter_record_catalog(session, 'retired large archive'):
        if identity['namespace'] != NAMESPACE:
            continue
        archive_records += 1
        if archive_records > LIMITS['maximumTargetRecords']:
            raise m.MigrationImportError('retired large target record budget exceeded')
        name = identity['key'].split(':', 1)[0]
        if name not in by_name:
            raise m.MigrationImportError('retired large target has unknown source table')
        if name != selected:
            continue
        table = by_name[name]
        observed = m._query(session, 'migration.record.get', identity)
        try:
            payload = json.loads(observed['value_json'])
            key = tuple(_value(v) for v in payload['primaryKeyValues'])
        except (ValueError, TypeError, KeyError):
            raise m.MigrationImportError('retired large target metadata is malformed') from None
        if len(key) != len(table['keys']) or any(not isinstance(v, str) and type(v) is not int for v in key) or name not in source.tables or source.point(name, table['keys'], table['keys'], key) is None:
            raise m.MigrationImportError('retired large target has no source row')
        if payload.get('kind') == 'row':
            expected = _root(table, key, _describe(source, table, key)[0])
            if observed != expected:
                raise m.MigrationImportError('retired large manifest differs from source')
            _verify_root(source, session, table, key, expected)
            rows_seen += 1
        elif payload.get('kind') == 'part':
            col, idx = payload.get('column'), payload.get('part')
            if type(col) is not int or not 0 <= col < len(table['columns']) or type(idx) is not int or idx < 0:
                raise m.MigrationImportError('retired large part identity is malformed')
            field = table['columns'][col]
            meta = source.cell_metadata(name, [field], table['keys'], key)[0]
            size, offset = meta.get('bytes', 0), idx * MAX_SOURCE_CHUNK_BYTES
            if meta['type'] not in ('text', 'blob') or size <= LIMITS['inlineCellBytes'] or offset >= size:
                raise m.MigrationImportError('retired large part has no source bytes')
            data = source.blob_slice(name, field, table['keys'], key, offset=offset, size=min(MAX_SOURCE_CHUNK_BYTES, size - offset), maximum_bytes=LIMITS['maximumRowBytes'])
            if observed != _part(table, key, col, idx, data):
                raise m.MigrationImportError('retired large part differs from source')
        else:
            raise m.MigrationImportError('retired large target node kind is invalid')
    return rows_seen


def import_archives(source, session, checkpoint, *, batch_rows, after_verified_prefix):
    m = _m()
    for table in _tables():
        domain = 'retired_large.' + table['name']
        progress = m._resume_or_empty(checkpoint, domain)
        _catalog(source, session, table['name'])
        digest = hashlib.sha256(domain.encode()).hexdigest()
        if progress and progress['rows'] == 0 and progress['sha256'] != digest:
            raise m.MigrationImportError('retired large checkpoint differs')
        count, last = 0, []
        with closing(source_rows(source, table, batch_rows=batch_rows)) as iterator:
            for row in iterator:
                root = row['_archive_snapshot']
                key = tuple(row[f] for f in table['keys'])
                if progress and count < progress['rows']:
                    _verify_root(source, session, table, key, root)
                else:
                    for part in _parts(source, table, key, root):
                        m._command(session, 'migration.record.restore', part)
                        m._verify_record(part, session)
                    m._command(session, 'migration.record.restore', root)
                    m._verify_record(root, session)
                count += 1
                digest = m._record_chain(digest, root)
                last = list(key)
                if progress and count == progress['rows'] and (digest != progress['sha256'] or (not progress['complete'] and last != progress['cursor'])):
                    raise m.MigrationImportError('retired large checkpoint differs')
                if count % batch_rows == 0 and (not progress or count > progress['rows']):
                    m._publish(checkpoint, domain, cursor=last, rows=count, digest=digest, complete=False, after_verified_prefix=after_verified_prefix)
        if progress and (count < progress['rows'] or (progress['complete'] and (count != progress['rows'] or digest != progress['sha256']))):
            raise m.MigrationImportError('retired large checkpoint differs')
        if _catalog(source, session, table['name']) != count:
            raise m.MigrationImportError('retired large archive catalog count differs')
        m._publish(checkpoint, domain, cursor=last, rows=count, digest=digest, complete=True, after_verified_prefix=after_verified_prefix)
