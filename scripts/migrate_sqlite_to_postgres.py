#!/usr/bin/env python3
"""Copy a stopped SQLite authority into empty external PostgreSQL storage."""

from __future__ import annotations

import argparse
from contextlib import contextmanager
from dataclasses import dataclass
import json
import os
from pathlib import Path
import sys
from typing import Any, Callable, Iterable, Iterator, Protocol, Sequence

_PROJECT_ROOT = Path(__file__).resolve().parents[1]
if str(_PROJECT_ROOT) not in sys.path:
    sys.path.insert(0, str(_PROJECT_ROOT))

try:
    from scripts import migrate_pg_to_sqlite as _reverse_migrator
except ModuleNotFoundError as exc:
    if exc.name != 'scripts':
        raise
    import migrate_pg_to_sqlite as _reverse_migrator

from lib.storage.tofudb_migration import offline_maintenance as _SQLITE_TOOLING
from lib.storage.tofudb_migration.sql_schema import SCHEMA_VERSION

_META_TABLE = 'storage_meta'
_MAX_BATCH_ROWS = 100_000
_sql_cache: dict[str, str] | None = None


class MigrationRefused(RuntimeError):
    """A fail-closed precondition prevented a target mutation."""


def _call(op: str, payload: dict[str, Any] | None = None) -> Any:
    from tofu_db import _ops_rust_bridge
    try:
        return _ops_rust_bridge.call(f'scripts.migrate_sql.{op}', payload or {})
    except _ops_rust_bridge.RustRpcError as exc:
        if exc.error_type == 'MigrationRefused':
            raise MigrationRefused(exc.message) from None
        raise


def _sql() -> dict[str, str]:
    global _sql_cache
    if _sql_cache is None:
        _sql_cache = _call('sql_catalog')['sqlite_to_pg']
    return _sql_cache


@dataclass(frozen=True, slots=True)
class ColumnSpec:
    name: str
    postgres_type: str


@dataclass(frozen=True, slots=True)
class MigrationOptions:
    source: Path
    dsn_secret_file: Path
    report: Path
    batch_rows: int = 1000
    tables: tuple[str, ...] = ()
    source_quiesced: bool = False
    connect_timeout: int = 10


class MigrationTarget(Protocol):
    def acquire_migration_lock(self) -> None: ...
    def validate_schema_version(self) -> int: ...
    def table_names(self) -> list[str]: ...
    def column_specs(self, table: str) -> list[ColumnSpec]: ...
    def row_count(self, table: str) -> int: ...
    def metadata_rows(self) -> list[tuple[str, str]]: ...
    def prepare_metadata_import(self) -> None: ...
    def insert_batch(self, table: str, columns: Sequence[ColumnSpec], rows: Sequence[Sequence[Any]]) -> None: ...
    def iter_batches(self, table: str, columns: Sequence[ColumnSpec], batch_rows: int) -> Iterator[list[tuple[Any, ...]]]: ...
    def reset_owned_sequences(self, tables: Sequence[str]) -> list[dict]: ...
    def commit(self) -> None: ...
    def rollback(self) -> None: ...
    def close(self) -> None: ...


def _quote_sqlite_identifier(value: str) -> str:
    return _call('quote_ident', {'value': value})


def _dsn_uses_verified_tls(dsn: str) -> bool:
    return bool(_call('dsn_uses_verified_tls', {'dsn': dsn}))


def read_dsn_secret(path: str | os.PathLike[str]) -> str:
    return str(_call('validate_dsn_secret', {'path': os.fspath(path), 'error_type': 'MigrationRefused'}))


def _report_contains_secret(value: Any, secret: str) -> bool:
    return bool(_call('report_contains_secret', {'value': value, 'secret': secret}))


def write_report(path: Path, report: dict[str, Any], *, dsn: str) -> None:
    _call('write_report', {'path': str(path), 'report': report, 'secret': dsn})


class SQLiteSnapshot:
    """One explicitly pinned, query-only SQLite transaction."""

    def __init__(self, connection, path: Path) -> None:
        self.connection, self.path, self._released = connection, path, False
        self.data_version_at_start = int(connection.execute(_sql()['sqlite_data_version']).fetchone()[0])

    def schema_version(self) -> int:
        row = self.connection.execute(_sql()['sqlite_schema_version'], ('schema_version',)).fetchone()
        return int(_call('validate_schema_version', {'raw_value': None if row is None else row[0], 'backend': 'sqlite'}))

    def table_names(self) -> list[str]:
        return [str(r[0]) for r in self.connection.execute(_sql()['sqlite_user_tables']).fetchall()]

    def column_names(self, table: str) -> list[str]:
        return [str(r[1]) for r in self.connection.execute(f'PRAGMA table_info({_quote_sqlite_identifier(table)})').fetchall()]

    def iter_batches(self, table: str, columns: Sequence[str], batch_rows: int) -> Iterator[list[tuple[Any, ...]]]:
        query = _call('build_table_sql', {'table': table, 'columns': list(columns)})['sqlite_select']
        cur = self.connection.execute(query)
        while rows := cur.fetchmany(batch_rows):
            yield [tuple(r) for r in rows]

    def release_and_current_data_version(self) -> int:
        if not self._released:
            self.connection.rollback()
            self._released = True
        return int(self.connection.execute(_sql()['sqlite_data_version']).fetchone()[0])


@contextmanager
def open_sqlite_snapshot(path: Path) -> Iterator[SQLiteSnapshot]:
    q = _sql()
    connection = _SQLITE_TOOLING.open_sqlite_tool_connection(path, writable=False)
    try:
        if int(connection.execute(q['sqlite_query_only']).fetchone()[0]) != 1:
            raise MigrationRefused('SQLite source did not enter query-only mode')
        connection.execute(q['sqlite_begin'])
        connection.execute(q['sqlite_all_tables']).fetchall()
        yield SQLiteSnapshot(connection, path)
    finally:
        try:
            if connection.in_transaction:
                connection.rollback()
        finally:
            connection.close()


@contextmanager
def _project_lease(data_dir: Path):
    from lib.storage.preflight import ProjectLease

    lease = ProjectLease(data_dir, owner_kind='offline_maintenance', owner_label='SQLite to PostgreSQL migration')
    lease.acquire()
    try:
        yield
    finally:
        lease.release()


def _cols_payload(columns: Sequence[ColumnSpec]) -> list[dict[str, str]]:
    return [{'name': c.name, 'postgres_type': c.postgres_type} for c in columns]


def _canonical_json(value: Any) -> str:
    return str(_call('canonical_json', {'value': _reverse_migrator._pack_cell(value)}))


def canonicalize_row(row: Sequence[Any], columns: Sequence[ColumnSpec]) -> tuple[Any, ...]:
    res = _call('canonicalize_row', {
        'row': [_reverse_migrator._pack_cell(v) for v in row], 'columns': _cols_payload(columns),
    })
    return tuple(_reverse_migrator._unpack_cell(v) for v in res)


def digest_batches(
    batches: Iterable[Sequence[Sequence[Any]]], columns: Sequence[ColumnSpec],
) -> _reverse_migrator.RowDigest:
    digest, col_payload = _reverse_migrator.RowDigest(), _cols_payload(columns)
    for batch in batches:
        if batch:
            digest._apply_state(_call('canonicalize_and_digest_batch', {
                'state': digest.as_dict(), 'columns': col_payload,
                'rows': [[_reverse_migrator._pack_cell(v) for v in r] for r in batch],
            }))
    return digest


def sequence_setval_state(maximum: Any) -> tuple[int, bool]:
    val, is_called = _call('sequence_setval_state', {'maximum': int(maximum) if maximum is not None else None})
    return int(val), bool(is_called)


class PsycopgMigrationTarget:
    """Thin offline adapter for PostgreSQL migration targets."""

    def __init__(self, dsn: str, connect_timeout: int) -> None:
        import psycopg
        from psycopg import sql
        from psycopg.rows import dict_row
        from psycopg.types.json import Json, Jsonb

        self._psycopg, self._sql, self._json, self._jsonb = psycopg, sql, Json, Jsonb
        self.connection = psycopg.connect(
            dsn, autocommit=False, row_factory=dict_row,
            application_name='tofu-sqlite-to-postgres-migration', connect_timeout=connect_timeout)

    def _run(self, stmt: Any, params: Any = None, *, fetch: str = ''):
        with self.connection.cursor() as cur:
            cur.execute(stmt, params) if params is not None else cur.execute(stmt)
            if fetch == 'one':
                return cur.fetchone()
            return cur.fetchall() if fetch == 'all' else None

    def acquire_migration_lock(self) -> None:
        spec, lock_sql = _call('sqlite_to_pg_pg_lock_spec'), _sql()['pg_advisory_lock']
        for stmt in spec['session_sql']:
            self._run(stmt)
        for ns, key in spec['advisory_locks']:
            self._run(lock_sql, (ns, key))

    def validate_schema_version(self) -> int:
        row = self._run(_sql()['pg_schema_version'], ('schema_version',), fetch='one')
        return int(_call('validate_schema_version', {
            'raw_value': None if row is None else row['meta_value'],
            'expected': SCHEMA_VERSION, 'backend': 'postgres',
        }))

    def table_names(self) -> list[str]:
        return [str(r['name']) for r in self._run(_sql()['pg_tables'], fetch='all')]

    def column_specs(self, table: str) -> list[ColumnSpec]:
        rows = self._run(_sql()['pg_columns'], ('public', table), fetch='all')
        return [ColumnSpec(str(r['column_name']), str(r['udt_name'])) for r in rows]

    def row_count(self, table: str) -> int:
        stmt = self._sql.SQL('SELECT COUNT(*) AS count FROM {}').format(self._sql.Identifier(table))
        return int(self._run(stmt, fetch='one')['count'])

    def metadata_rows(self) -> list[tuple[str, str]]:
        return [(str(r['meta_key']), str(r['meta_value'])) for r in self._run(_sql()['pg_meta_rows'], fetch='all')]

    def prepare_metadata_import(self) -> None:
        self._run(_sql()['pg_delete_meta'])

    def _adapt_value(self, value: Any, column: ColumnSpec) -> Any:
        if value is None:
            return None
        pg_type = column.postgres_type.lower()
        if pg_type in {'json', 'jsonb'}:
            parsed = json.loads(_canonical_json(value))
            return self._jsonb(parsed) if pg_type == 'jsonb' else self._json(parsed)
        if pg_type in {'bool', 'boolean'}:
            return bool(value)
        return bytes(value) if pg_type == 'bytea' else value

    def insert_batch(self, table: str, columns: Sequence[ColumnSpec], rows: Sequence[Sequence[Any]]) -> None:
        if not rows:
            return
        ids = self._sql.SQL(', ').join(self._sql.Identifier(c.name) for c in columns)
        phs = self._sql.SQL(', ').join(self._sql.Placeholder() for _ in columns)
        stmt = self._sql.SQL('INSERT INTO {} ({}) VALUES ({})').format(self._sql.Identifier(table), ids, phs)
        adapted = [tuple(self._adapt_value(v, c) for v, c in zip(row, columns)) for row in rows]
        with self.connection.cursor() as cur:
            cur.executemany(stmt, adapted)

    def iter_batches(self, table: str, columns: Sequence[ColumnSpec], batch_rows: int) -> Iterator[list[tuple[Any, ...]]]:
        ids = self._sql.SQL(', ').join(self._sql.Identifier(c.name) for c in columns)
        stmt = self._sql.SQL('SELECT {} FROM {}').format(ids, self._sql.Identifier(table))
        with self.connection.cursor() as cur:
            cur.execute(stmt)
            while rows := cur.fetchmany(batch_rows):
                yield [tuple(r[c.name] for c in columns) for r in rows]

    def reset_owned_sequences(self, tables: Sequence[str]) -> list[dict]:
        if not tables:
            return []
        q = _sql()
        seq_rows = [dict(r) for r in self._run(q['pg_owned_sequences'], (list(tables),), fetch='all')]
        corrected: list[dict] = []
        for row in seq_rows:
            if not (seq_name := row.get('sequence_name')):
                continue
            stmt = self._sql.SQL('SELECT MAX({}) AS maximum FROM {}').format(
                self._sql.Identifier(row['column_name']), self._sql.Identifier(row['table_name']))
            maximum = self._run(stmt, fetch='one')['maximum']
            next_val, is_called = sequence_setval_state(maximum)
            self._run(q['pg_setval'], (seq_name, next_val, is_called))
            corrected.append({'table': str(row['table_name']), 'column': str(row['column_name']), 'maximum': maximum})
        return corrected

    def commit(self) -> None:
        self.connection.commit()

    def rollback(self) -> None:
        self.connection.rollback()

    def close(self) -> None:
        self.connection.close()


def _connect_target(dsn: str, connect_timeout: int) -> MigrationTarget:
    return PsycopgMigrationTarget(dsn, connect_timeout)


def _validate_source_file(path: Path) -> None:
    _call('validate_source_file', {'path': str(path)})


def _require_project_data_path(path: Path, label: str) -> None:
    _call('require_project_data_path', {
        'path': str(path), 'project_root': str(_PROJECT_ROOT),
        'label': label, 'error_type': 'MigrationRefused',
    })


def _ordered_tables(tables: Iterable[str]) -> list[str]:
    return list(_call('ordered_tables', {'tables': list(tables)}))


def _base_report(options: MigrationOptions, *, planned: bool = False) -> dict[str, Any]:
    return _call('sqlite_to_pg_base_report', {
        'source': str(options.source), 'dsn_secret_file': str(options.dsn_secret_file),
        'schema_version': SCHEMA_VERSION, 'batch_rows': int(options.batch_rows),
        'source_quiesced': bool(options.source_quiesced), 'tables': list(options.tables),
        'planned': bool(planned),
    })


def _preflight_tables(
    source: SQLiteSnapshot, target: MigrationTarget, requested: Sequence[str], report: dict[str, Any],
) -> tuple[list[str], bool]:
    res = _call('preflight_tables', {
        'source_tables': source.table_names(), 'target_tables': target.table_names(), 'requested': list(requested),
    })
    report['table_mapping'] = res['table_mapping']
    if res.get('error'):
        raise MigrationRefused(str(res['error']))
    return list(res['selected']), bool(res['is_full'])


def _validate_empty_target(target: MigrationTarget, target_tables: Sequence[str], report: dict[str, Any]) -> None:
    metadata = target.metadata_rows()
    report['target_initial_metadata'] = metadata
    nonempty = {t: c for t in target_tables if t != _META_TABLE and (c := target.row_count(t))}
    report['target_nonempty_tables'] = nonempty
    _call('validate_empty_target', {
        'metadata': [list(m) for m in metadata], 'expected_schema_version': SCHEMA_VERSION, 'nonempty': nonempty,
    })


def run_migration(
    options: MigrationOptions, *, dsn: str,
    target_factory: Callable[[str, int], MigrationTarget] = _connect_target,
    lease_factory: Callable[[Path], Any] = _project_lease,
    source_factory: Callable[[Path], Any] = open_sqlite_snapshot,
) -> dict[str, Any]:
    """Execute one migration using injectable offline source/target seams."""
    if not options.source_quiesced:
        raise MigrationRefused('execution requires an explicit stopped-write source assertion')
    if not 1 <= options.batch_rows <= _MAX_BATCH_ROWS:
        raise MigrationRefused('batch_rows must be between 1 and 100000')
    _validate_source_file(options.source)
    report = _base_report(options)
    write_report(options.report, report, dsn=dsn)
    target: MigrationTarget | None = None
    try:
        with lease_factory(options.source.parent):
            report['source']['project_lease'] = 'acquired'
            with source_factory(options.source) as source:
                src_ver = source.schema_version()
                report['source']['schema_version'] = src_ver
                report['source']['data_version_at_start'] = source.data_version_at_start
                _call('validate_schema_version', {'raw_value': src_ver, 'expected': SCHEMA_VERSION, 'backend': 'sqlite'})

                target = target_factory(dsn, options.connect_timeout)
                target.acquire_migration_lock()
                report['target']['advisory_locks'] = _call('sqlite_to_pg_pg_lock_spec')['advisory_lock_labels']
                dst_ver = target.validate_schema_version()
                report['target']['schema_version'] = dst_ver
                if dst_ver != SCHEMA_VERSION:
                    raise MigrationRefused('PostgreSQL target schema does not match the current version')

                target_tables = target.table_names()
                selected, is_full = _preflight_tables(source, target, options.tables, report)
                report['is_full_migration'] = is_full
                _validate_empty_target(target, target_tables, report)
                write_report(options.report, report, dsn=dsn)

                for table in selected:
                    target_columns = target.column_specs(table)
                    target_names = [c.name for c in target_columns]
                    col_check = _call('sqlite_to_pg_validate_table_columns', {
                        'table': table, 'source_names': source.column_names(table), 'target_names': target_names,
                    })
                    if not col_check['ok']:
                        report['tables'][table] = col_check['mismatch_report']
                        write_report(options.report, report, dsn=dsn)
                        raise MigrationRefused(str(col_check['error']))
                    if col_check['prepare_metadata']:
                        target.prepare_metadata_import()

                    src_digest, col_payload = _reverse_migrator.RowDigest(), _cols_payload(target_columns)
                    batches = rows = 0
                    for batch in source.iter_batches(table, target_names, options.batch_rows):
                        src_digest._apply_state(_call('canonicalize_and_digest_batch', {
                            'state': src_digest.as_dict(), 'columns': col_payload,
                            'rows': [[_reverse_migrator._pack_cell(v) for v in r] for r in batch],
                        }))
                        target.insert_batch(table, target_columns, batch)
                        batches += 1
                        rows += len(batch)

                    dst_digest = digest_batches(target.iter_batches(table, target_columns, options.batch_rows), target_columns)
                    tbl = _call('sqlite_to_pg_table_report', {
                        'columns': target_names, 'source_digest': src_digest.as_dict(),
                        'target_digest': dst_digest.as_dict(), 'batches': batches, 'rows_inserted': rows,
                    })
                    report['tables'][table] = tbl['table_report']
                    write_report(options.report, report, dsn=dsn)
                    if not tbl['equal']:
                        raise MigrationRefused('row count or duplicate-sensitive digest mismatch')

                report['sequence_corrections'] = target.reset_owned_sequences(selected)
                end_ver = source.release_and_current_data_version()
                report['source']['data_version_after_snapshot_release'] = end_ver
                if end_ver != source.data_version_at_start:
                    raise MigrationRefused('SQLite source changed during the stopped-write migration')

                target.commit()
                report = _call('sqlite_to_pg_finalize_report', {'report': report, 'is_full': is_full})
                write_report(options.report, report, dsn=dsn)
                return report
    except BaseException as exc:
        if target is not None:
            try:
                target.rollback()
            except BaseException:
                pass
        try:
            write_report(options.report, _call('sqlite_to_pg_fail_report', {'report': report, 'exc_type': type(exc).__name__}), dsn=dsn)
        except BaseException:
            pass
        raise
    finally:
        if target is not None:
            target.close()


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--source', default='data/tofu.db')
    parser.add_argument('--postgres-dsn-file', required=True)
    parser.add_argument('--report', default='data/sqlite-to-postgres.report.json')
    parser.add_argument('--batch-rows', type=int, default=1000)
    parser.add_argument('--connect-timeout', type=int, default=10)
    parser.add_argument('--table', dest='tables', action='append', default=[])
    parser.add_argument('--execute', action='store_true')
    parser.add_argument('--source-quiesced', action='store_true')
    parser.add_argument('--confirm-empty-target', action='store_true')
    return parser


def _safe_summary(report: dict[str, Any], report_path: Path) -> dict[str, Any]:
    return _call('sqlite_to_pg_safe_summary', {'report': report, 'report_path': str(report_path)})


def main(
    argv: Iterable[str] | None = None, *,
    target_factory: Callable[[str, int], MigrationTarget] | None = None,
    lease_factory: Callable[[Path], Any] | None = None,
    source_factory: Callable[[Path], Any] | None = None,
) -> int:
    args = _parser().parse_args(argv)
    raw_source = Path(args.source)
    source_candidate = raw_source if raw_source.is_absolute() else Path.cwd() / raw_source
    report_path = Path(args.report).resolve()
    try:
        v = _call('sqlite_to_pg_validate_cli', {
            'source_candidate': str(source_candidate), 'report_path': str(report_path),
            'project_root': str(_PROJECT_ROOT), 'batch_rows': int(args.batch_rows),
            'connect_timeout': int(args.connect_timeout), 'execute': bool(args.execute),
            'source_quiesced': bool(args.source_quiesced),
            'confirm_empty_target': bool(args.confirm_empty_target), 'dsn_file': str(args.postgres_dsn_file),
        })
        dsn = str(v['dsn'])
        options = MigrationOptions(
            source=Path(v['source']), dsn_secret_file=Path(v['dsn_secret_file']),
            report=Path(v['report']), batch_rows=args.batch_rows, tables=tuple(args.tables),
            source_quiesced=bool(args.source_quiesced), connect_timeout=args.connect_timeout)
        if not args.execute:
            planned = _base_report(options, planned=True)
            write_report(report_path, planned, dsn=dsn)
            print(json.dumps(_safe_summary(planned, report_path), sort_keys=True))
            return 0
        report = run_migration(
            options, dsn=dsn, target_factory=target_factory or _connect_target,
            lease_factory=lease_factory or _project_lease, source_factory=source_factory or open_sqlite_snapshot)
        print(json.dumps(_safe_summary(report, report_path), sort_keys=True))
        return 0
    except BaseException as exc:
        print(json.dumps({
            'status': 'failed', 'cutoverReady': False,
            'errorType': type(exc).__name__, 'report': str(report_path),
        }, sort_keys=True))
        return 2


if __name__ == '__main__':
    raise SystemExit(main())

__all__ = [
    'ColumnSpec', 'MigrationOptions', 'MigrationRefused', 'PsycopgMigrationTarget',
    'SQLiteSnapshot', 'canonicalize_row', 'digest_batches', 'main', 'open_sqlite_snapshot',
    'read_dsn_secret', 'run_migration', 'sequence_setval_state', 'write_report',
]
