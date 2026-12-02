#!/usr/bin/env python3
"""Snapshot PostgreSQL into a new, verified SQLite authority file."""

from __future__ import annotations

import argparse
import base64
import ctypes
from contextlib import contextmanager
import datetime as dt
import json
import math
import os
from pathlib import Path
import struct
import subprocess
import sys
import time
from typing import Iterable, Sequence

_PROJECT_ROOT = Path(__file__).resolve().parents[1]
if str(_PROJECT_ROOT) not in sys.path:
    sys.path.insert(0, str(_PROJECT_ROOT))

from lib.storage.tofudb_migration import offline_maintenance as _PG_TOOLING
from lib.storage.tofudb_migration import offline_maintenance as _SQLITE_TOOLING
from lib.storage.tofudb_migration.sql_schema import init_sqlite_schema

_MALLOC_TRIM_UNSET = object()
_malloc_trim_fn = _MALLOC_TRIM_UNSET
_sql_cache: dict[str, object] | None = None


def _call(op: str, payload: dict | None = None):
    from tofu_db import _ops_rust_bridge
    return _ops_rust_bridge.call(f'scripts.migrate_sql.{op}', payload or {})


def _sql() -> dict:
    global _sql_cache
    if _sql_cache is None:
        _sql_cache = _call('sql_catalog')['pg_to_sqlite']
    return _sql_cache


def _pack_cell(value, *, allow_json: bool = True):
    if value is None or isinstance(value, (bool, str)):
        return value
    if isinstance(value, int):
        return value if -(1 << 63) <= value < (1 << 63) else {'__tofu_t': 'I', 'v': str(value)}
    if isinstance(value, float):
        return value if math.isfinite(value) else {'__tofu_t': 'F', 'v': base64.b64encode(struct.pack('!d', value)).decode('ascii')}
    if isinstance(value, (bytes, bytearray, memoryview)):
        return {'__tofu_t': 'B', 'v': base64.b64encode(bytes(value)).decode('ascii')}
    if allow_json:
        if isinstance(value, dt.datetime):
            return {'__tofu_t': 'DT', 'v': value.isoformat(sep=' ')}
        if isinstance(value, dt.date):
            return {'__tofu_t': 'D', 'v': value.isoformat()}
        if isinstance(value, (dict, list)):
            return value
    return {'__tofu_t': 'O', 'v': str(value)}


def _unpack_cell(value):
    if isinstance(value, dict) and '__tofu_t' in value:
        tag, raw = value['__tofu_t'], value['v']
        if tag == 'B':
            return base64.b64decode(raw)
        if tag == 'I':
            return int(raw)
        if tag == 'F':
            return struct.unpack('!d', base64.b64decode(raw))[0]
    return value


@contextmanager
def _migration_lock(target: str):
    lock_path = _PROJECT_ROOT / 'data' / '.pg_to_sqlite_migration.lock'
    lock_path.parent.mkdir(parents=True, exist_ok=True)
    handle = lock_path.open('a+', encoding='utf-8')
    try:
        try:
            import fcntl
            fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        except (ImportError, BlockingIOError, OSError) as exc:
            raise RuntimeError(
                f'another PostgreSQL→SQLite migration is already running; refusing concurrent copy (lock={lock_path})') from exc
        handle.seek(0)
        handle.truncate()
        handle.write(json.dumps({
            'pid': os.getpid(), 'target': str(target),
            'started_at': dt.datetime.now(dt.timezone.utc).isoformat(),
        }, sort_keys=True))
        handle.flush()
        os.fsync(handle.fileno())
        yield
    finally:
        try:
            import fcntl
            fcntl.flock(handle.fileno(), fcntl.LOCK_UN)
        except (ImportError, OSError):
            pass
        handle.close()


def _quote_ident(value: str) -> str:
    return _call('quote_ident', {'value': value})


def _require_project_data_path(path: Path, label: str) -> None:
    _call('require_project_data_path', {
        'path': str(path), 'project_root': str(_PROJECT_ROOT), 'label': label, 'error_type': 'ValueError',
    })


def _sqlite_type(udt_name: str) -> str:
    return _call('pg_sqlite_type', {'udt_name': udt_name})


def _convert_value(value, udt_name: str):
    return _unpack_cell(_call('convert_value', {'value': _pack_cell(value), 'udt_name': udt_name}))


class RowDigest:
    """Order-independent, duplicate-sensitive 256-bit table checksum."""

    __slots__ = ('count', 'xor256', 'sum256', 'canonical_bytes')

    def __init__(self):
        self.count = self.xor256 = self.sum256 = self.canonical_bytes = 0

    def _apply_state(self, state: dict) -> None:
        self.count, self.canonical_bytes = int(state['rows']), int(state['canonical_bytes'])
        self.xor256, self.sum256 = int(state['xor_sha256'], 16), int(state['sum_sha256'], 16)

    def add(self, row: Sequence) -> None:
        self.add_batch((row,))

    def add_batch(self, rows: Sequence[Sequence]) -> None:
        if rows:
            self._apply_state(_call('digest_rows_update', {
                'state': self.as_dict(),
                'rows': [[_pack_cell(v, allow_json=False) for v in row] for row in rows],
            }))

    def as_dict(self) -> dict:
        return {
            'rows': self.count, 'xor_sha256': f'{self.xor256:064x}',
            'sum_sha256': f'{self.sum256:064x}', 'canonical_bytes': self.canonical_bytes,
        }

    def signature(self) -> tuple[int, int, int]:
        return self.count, self.xor256, self.sum256


def _read_dsn_secret(path: str | os.PathLike[str]) -> str:
    return _call('validate_dsn_secret', {'path': os.fspath(path), 'error_type': 'RuntimeError'})


def _source_quiescence_state(conn, *, exclude_pids=()) -> dict:
    q = _sql()
    previous = conn.autocommit
    conn.autocommit = True
    try:
        with conn.cursor() as cur:
            cur.execute(q['show_read_only'])
            ro_raw = str(cur.fetchone()[0])
            cur.execute(q['backend_pid'])
            own_pid = int(cur.fetchone()[0])
            cur.execute(q['peer_activity'])
            activity = [[int(r[0]), r[1], r[2]] for r in cur.fetchall()]
        res = _call('pg_to_sqlite_build_quiescence', {
            'read_only_raw': ro_raw, 'own_pid': own_pid,
            'exclude_pids': [int(p) for p in exclude_pids], 'activity_rows': activity,
        })
        res['peer_sample'] = [tuple(p) for p in res['peer_sample']]
        return res
    finally:
        conn.autocommit = previous


def _probe_source_quiescence(dsn: str, *, exclude_pids=()) -> dict:
    probe = _PG_TOOLING.open_postgres_tool_connection(
        dsn, connect_timeout=10, application_name='tofu-pg-to-sqlite-quiescence-check')
    try:
        return _source_quiescence_state(probe, exclude_pids=exclude_pids)
    finally:
        probe.close()


def _release_source_snapshot(conn) -> str:
    if getattr(conn, 'closed', True):
        return 'already_closed'
    outcome = 'rolled_back'
    try:
        _PG_TOOLING.release_postgres_tool_snapshot(conn)
    except Exception as exc:
        outcome = f'already_disconnected:{type(exc).__name__}'
    try:
        if not getattr(conn, 'closed', True):
            conn.close()
    except Exception as exc:
        if outcome == 'rolled_back':
            outcome = f'close_failed:{type(exc).__name__}'
    return outcome


def _probe_source_quiescence_at_end(dsn: str, *, exclude_pids=(), required: bool) -> dict:
    try:
        return _probe_source_quiescence(dsn, exclude_pids=exclude_pids)
    except Exception as exc:
        if required:
            raise
        return _call('pg_to_sqlite_format_probe_error', {'exc_type': type(exc).__name__, 'exc_msg': str(exc)})


def _connect_source(args, dsn: str):
    from psycopg2 import extras

    conn = _PG_TOOLING.open_postgres_tool_connection(
        dsn, connect_timeout=args.connect_timeout, application_name='tofu-pg-to-sqlite')
    source_quiescence = _source_quiescence_state(conn)
    extras.register_default_json(conn, loads=lambda raw: raw)
    extras.register_default_jsonb(conn, loads=lambda raw: raw)
    conn.set_session(isolation_level='REPEATABLE READ', readonly=True, autocommit=False)
    with conn.cursor() as cur:
        for stmt in _sql()['session_timeouts']:
            cur.execute(stmt)
    return conn, {'dsn': '[redacted]'}, source_quiescence


def _migration_verdict(
    *, is_full: bool, source_quiesced: bool, read_only_at_start: bool, read_only_at_end: bool,
    peer_sessions_at_start: int = 0, peer_sessions_at_end: int = 0,
) -> tuple[str, bool, str]:
    res = _call('migration_verdict', {
        'is_full': bool(is_full), 'source_quiesced': bool(source_quiesced),
        'read_only_at_start': bool(read_only_at_start), 'read_only_at_end': bool(read_only_at_end),
        'peer_sessions_at_start': int(peer_sessions_at_start or 0),
        'peer_sessions_at_end': int(peer_sessions_at_end or 0),
    })
    return str(res['status']), bool(res['cutover_ready']), str(res['cutover_reason'])


def _initialize_target(target: Path) -> None:
    if target.exists():
        raise FileExistsError(f'target already exists: {target}; choose a new path (never overwrite)')
    target.parent.mkdir(parents=True, exist_ok=True)
    try:
        init_sqlite_schema(target, timeout=600.0)
    except subprocess.TimeoutExpired as exc:
        raise RuntimeError('SQLite schema bootstrap timed out after 600s') from exc
    if not target.is_file():
        raise RuntimeError('SQLite schema bootstrap returned without target file')
    q = _sql()
    check = _SQLITE_TOOLING.open_sqlite_candidate_connection(
        target, canonical_path=_PROJECT_ROOT / 'data' / 'tofu.db', writable=False)
    try:
        integrity = check.execute(q['sqlite_quick_check']).fetchone()[0]
        table_count = int(check.execute(q['sqlite_table_count']).fetchone()[0])
    finally:
        check.close()
    if integrity != 'ok' or table_count == 0:
        raise RuntimeError(f'SQLite schema bootstrap validation failed: quick_check={integrity!r}, tables={table_count}')


def _source_tables(conn) -> list[str]:
    with conn.cursor() as cur:
        cur.execute(_sql()['source_tables'])
        return [row[0] for row in cur.fetchall()]


def _source_columns(conn, table: str) -> list[dict]:
    q = _sql()
    with conn.cursor() as cur:
        cur.execute(q['source_columns'], (table,))
        raw_cols = cur.fetchall()
        cur.execute(q['source_pks'], (table,))
        pk = {row[0] for row in cur.fetchall()}
    return [
        {'name': r[0], 'data_type': r[1], 'udt_name': r[2], 'nullable': r[3] == 'YES',
         'default': r[4], 'ordinal': int(r[5]), 'pk': r[0] in pk}
        for r in raw_cols
    ]


def _target_columns(db, table: str) -> list[str]:
    return [row[1] for row in db.execute(f'PRAGMA table_info({_quote_ident(table)})').fetchall()]


def _create_archive_table(db, table: str, columns: list[dict]) -> None:
    meta = _call('type_metadata')
    _SQLITE_TOOLING.create_portable_archive_table(
        db, table, columns, derived_types=frozenset(meta['derived_pg_types']), type_map=dict(meta['type_map']))


def _ensure_portable_columns(db, table: str, columns: list[dict]) -> list[dict]:
    plan = _call('pg_to_sqlite_plan_portable_columns', {
        'source_columns': columns, 'target_columns': _target_columns(db, table),
    })
    if plan['create_archive']:
        _SQLITE_TOOLING.create_portable_archive_table(
            db, table, columns, derived_types=frozenset(plan['derived_pg_types']), type_map=dict(plan['type_map']))
    for col in plan['add_columns']:
        _SQLITE_TOOLING.add_portable_archive_column(db, table, col, type_map=dict(plan['type_map']))
    return plan['portable']


def _recommended_fetch_rows(source, table: str, requested: int, batch_bytes: int) -> int:
    with source.cursor() as cur:
        cur.execute(_sql()['relation_size'], (table,))
        row = cur.fetchone()
    if not row:
        return requested
    return int(_call('recommended_fetch_rows', {
        'bytes': int(row[0]), 'rows': int(row[1]),
        'requested': int(requested), 'batch_bytes': int(batch_bytes),
    }))


def _copy_table(
    source, target, table: str, columns: list[dict], batch_rows: int, batch_bytes: int,
) -> tuple[RowDigest, dict]:
    from psycopg2 import sql

    q = _sql()
    names, udt_names = [c['name'] for c in columns], [c['udt_name'] for c in columns]
    sqls = _call('build_table_sql', {'table': table, 'columns': names})
    select_sql = sql.SQL('SELECT {} FROM {}').format(
        sql.SQL(', ').join(sql.Identifier(n) for n in names), sql.Identifier(table))
    fetch_rows = _recommended_fetch_rows(source, table, batch_rows, batch_bytes)
    digest, started = RowDigest(), time.monotonic()
    batches = commits = checkpoints = last_cp = 0
    checkpoint_at = max(batch_bytes * 4, 64 * 1024 * 1024)
    with _SQLITE_TOOLING.write_transaction(target):
        target.execute(sqls['sqlite_delete'])

    with source.cursor(name=sqls['pg_cursor_name']) as cur:
        cur.itersize = fetch_rows
        cur.execute(select_sql)
        while rows := cur.fetchmany(fetch_rows):
            res = _call('convert_and_digest_batch', {
                'state': digest.as_dict(), 'udt_names': udt_names,
                'rows': [[_pack_cell(v) for v in row] for row in rows],
            })
            del rows
            conv = res['rows']
            with _SQLITE_TOOLING.write_transaction(target):
                target.executemany(sqls['sqlite_insert'], (tuple(_unpack_cell(c) for c in r) for r in conv))
            del conv
            digest._apply_state(res['state'])
            batches += 1
            commits += 1
            if digest.canonical_bytes - last_cp >= checkpoint_at:
                target.execute(q['sqlite_wal_truncate']).fetchone()
                checkpoints += 1
                last_cp = digest.canonical_bytes
            if batches % 25 == 0:
                print(f'  {table}: {digest.count:,} rows, {digest.canonical_bytes / (1024 ** 2):.1f} MiB canonical', flush=True)
            if fetch_rows <= 64:
                _trim_process_heap()
    return digest, {
        'duration_s': round(time.monotonic() - started, 3), 'fetch_rows': fetch_rows,
        'batches': batches, 'commits': commits, 'checkpoints': checkpoints,
    }


def _trim_process_heap() -> bool:
    global _malloc_trim_fn
    try:
        if _malloc_trim_fn is _MALLOC_TRIM_UNSET:
            trim = ctypes.CDLL(None).malloc_trim
            trim.argtypes, trim.restype = [ctypes.c_size_t], ctypes.c_int
            _malloc_trim_fn = trim
        return False if _malloc_trim_fn is None else bool(_malloc_trim_fn(0))
    except (AttributeError, OSError, TypeError, ValueError):
        _malloc_trim_fn = None
        return False


def _recommended_target_fetch_rows(
    db, table: str, expected_rows: int | None, requested: int, batch_bytes: int,
) -> int:
    stored_bytes: int | None = None
    if expected_rows and expected_rows > 0:
        try:
            row = db.execute(_sql()['sqlite_dbstat'], (table,)).fetchone()
            val = int(row[0]) if row else 0
            stored_bytes = val if val > 0 else None
        except Exception:
            stored_bytes = None
    return int(_call('recommended_fetch_rows', {
        'bytes': stored_bytes, 'rows': int(expected_rows) if expected_rows else None,
        'requested': int(requested), 'batch_bytes': int(batch_bytes), 'fallback_cap': 64,
    }))


def _digest_target(
    db, table: str, columns: list[dict], fetch_rows: int = 10_000, *,
    expected_rows: int | None = None, batch_bytes: int = 64 * 1024 * 1024,
) -> RowDigest:
    query = _call('build_table_sql', {'table': table, 'columns': [c['name'] for c in columns]})['sqlite_select']
    digest = RowDigest()
    fetch_rows = _recommended_target_fetch_rows(db, table, expected_rows, fetch_rows, batch_bytes)
    cur = db.execute(query)
    while rows := cur.fetchmany(fetch_rows):
        digest.add_batch([tuple(row) for row in rows])
    return digest


def _rebuild_derived(db) -> None:
    q = _sql()
    tables = {r[0] for r in db.execute(q['sqlite_table_names']).fetchall()}
    if 'conversations_fts' in tables and 'conversations' in tables:
        with _SQLITE_TOOLING.write_transaction(db):
            for stmt in q['sqlite_rebuild_fts']:
                db.execute(stmt)


def _verify_reopened_target(
    target_path: Path, table_columns: dict[str, list[dict]], report: dict, batch_bytes: int,
) -> str:
    q = _sql()
    reopened = _SQLITE_TOOLING.open_sqlite_candidate_connection(
        target_path, canonical_path=_PROJECT_ROOT / 'data' / 'tofu.db', writable=False)
    try:
        total = len(table_columns)
        for pos, (table, cols) in enumerate(table_columns.items(), start=1):
            started = time.monotonic()
            expected = report['tables'][table]['source']
            got = _digest_target(reopened, table, cols, expected_rows=int(expected['rows']), batch_bytes=batch_bytes).as_dict()
            _call('pg_to_sqlite_verify_table', {'table': table, 'expected': expected, 'got': got})
            print(f'  reopen {pos}/{total}: {table} ({time.monotonic() - started:.1f}s)', flush=True)
        integrity = reopened.execute(q['sqlite_integrity_check']).fetchone()[0]
        if integrity != 'ok':
            raise RuntimeError(f'cross-reopen integrity_check failed: {integrity}')
        return 'ok'
    finally:
        reopened.close()


def _suspend_nonunique_indexes(db) -> list[tuple[str, str]]:
    return _SQLITE_TOOLING.suspend_nonunique_indexes(db)


def _restore_indexes(db, indexes: list[tuple[str, str]]) -> None:
    q = _sql()
    total = len(indexes)
    for pos, (name, ddl) in enumerate(indexes, start=1):
        started = time.monotonic()
        _SQLITE_TOOLING.restore_index(db, ddl)
        cp = db.execute(q['sqlite_wal_truncate']).fetchone()
        if cp and int(cp[0]) != 0:
            raise RuntimeError(f'index checkpoint remained busy after {name}: {cp}')
        db.execute(q['sqlite_shrink_memory'])
        _trim_process_heap()
        print(f'  index {pos}/{total}: {name} ({time.monotonic() - started:.1f}s)', flush=True)


def _write_report(path: Path, report: dict) -> None:
    _call('write_report', {'path': str(path), 'report': report})


def _fsync_database(path: Path) -> None:
    _call('fsync_database', {'path': str(path)})


def _remove_closed_sqlite_sidecars(path: Path) -> list[str]:
    return _call('remove_closed_sqlite_sidecars', {'path': str(path)})


def migrate(args) -> dict:
    q = _sql()
    target_path = Path(args.target).resolve()
    report_path = Path(args.report or (str(target_path) + '.report.json')).resolve()
    if report_path == target_path:
        raise ValueError('report path must differ from target database path')
    _require_project_data_path(target_path, 'target')
    _require_project_data_path(report_path, 'report')

    target_path.parent.mkdir(parents=True, exist_ok=True)
    os.environ['SQLITE_TMPDIR'] = str(target_path.parent)

    dsn = _read_dsn_secret(args.postgres_dsn_file)
    _initialize_target(target_path)
    source, source_label, start_q = _connect_source(args, dsn)
    source_dsn = source.dsn
    try:
        report = _call('pg_to_sqlite_build_initial_report', {
            'target': str(target_path), 'source_quiesced': bool(args.source_quiesced),
            'read_only_at_start': bool(start_q['default_transaction_read_only']),
            'other_client_sessions_at_start': int(start_q['other_client_sessions']),
            'peer_sample_at_start': [list(p) for p in start_q['peer_sample']],
            'source_label': source_label, 'tables': list(args.tables or []),
        })
    except Exception:
        source.close()
        raise
    _write_report(report_path, report)

    target = _SQLITE_TOOLING.open_sqlite_candidate_connection(
        target_path, canonical_path=_PROJECT_ROOT / 'data' / 'tofu.db', writable=True)
    bulk_plan = _call('pg_to_sqlite_bulk_load_plan', {
        'suspended_indexes': 0, 'batch_rows': int(args.batch_rows),
        'batch_bytes_mib': int(args.batch_bytes_mib), 'sqlite_tmpdir': str(target_path.parent),
    })
    for pragma in bulk_plan['pragmas']:
        target.execute(pragma)
    suspended_indexes = _suspend_nonunique_indexes(target)
    report['bulk_load'] = {**bulk_plan['bulk_load'], 'suspended_nonunique_indexes': len(suspended_indexes)}
    _write_report(report_path, report)

    table_columns: dict[str, list[dict]] = {}
    try:
        with source.cursor() as cur:
            cur.execute(q['snapshot_version'])
            report['source_snapshot'], report['source_version'] = cur.fetchone()

        selected = _call('pg_to_sqlite_select_tables', {
            'all_tables': _source_tables(source), 'requested': list(args.tables or []),
        })
        batch_bytes = args.batch_bytes_mib * 1024 * 1024
        for idx, table in enumerate(selected, 1):
            print(f'[{idx}/{len(selected)}] copying {table}', flush=True)
            src_cols = _source_columns(source, table)
            with _SQLITE_TOOLING.write_transaction(target):
                portable = _ensure_portable_columns(target, table, src_cols)
            table_columns[table] = portable
            skipped = [c['name'] for c in src_cols if c not in portable]
            src_digest, metrics = _copy_table(source, target, table, portable, args.batch_rows, batch_bytes)
            dst_digest = _digest_target(target, table, portable, expected_rows=src_digest.count, batch_bytes=batch_bytes)
            tbl = _call('pg_to_sqlite_table_report', {
                'table': table, 'portable_names': [c['name'] for c in portable], 'skipped': skipped,
                'source_digest': src_digest.as_dict(), 'target_digest': dst_digest.as_dict(), 'metrics': metrics,
            })
            report['tables'][table] = tbl['table_report']
            _write_report(report_path, report)
            if not tbl['equal']:
                raise RuntimeError(f'row verification failed for table {table}')
            target.execute(q['sqlite_wal_truncate'])

        report['source_snapshot_release'] = _release_source_snapshot(source)
        _write_report(report_path, report)
        _rebuild_derived(target)
        print(f'rebuilding {len(suspended_indexes)} secondary indexes', flush=True)
        _restore_indexes(target, suspended_indexes)
        target.execute(q['sqlite_wal_truncate'])
        fk_errors = [list(r) for r in target.execute(q['sqlite_fk_check']).fetchall()]
        integrity = target.execute(q['sqlite_integrity_check']).fetchone()[0]
        is_full = not args.tables
        if fk_errors and is_full:
            raise RuntimeError(f'foreign_key_check reported {len(fk_errors)} violation(s)')
        if integrity != 'ok':
            raise RuntimeError(f'SQLite integrity_check failed: {integrity}')
        target.close()
        target = None
        _fsync_database(target_path)

        _verify_reopened_target(target_path, table_columns, report, batch_bytes)
        removed_sidecars = _remove_closed_sqlite_sidecars(target_path)
        _fsync_database(target_path)

        end_q = _probe_source_quiescence_at_end(source_dsn, required=bool(args.source_quiesced))
        st = target_path.stat()
        report = _call('pg_to_sqlite_finalize_report', {
            'report': report, 'is_full': is_full, 'source_quiesced': bool(args.source_quiesced),
            'read_only_at_start': bool(start_q['default_transaction_read_only']),
            'read_only_at_end': end_q['default_transaction_read_only'],
            'peer_sessions_at_start': int(start_q['other_client_sessions']),
            'peer_sessions_at_end': end_q['other_client_sessions'],
            'peer_sample_at_end': [list(p) for p in end_q['peer_sample']],
            'end_probe_error': end_q.get('probe_error'), 'foreign_key_errors': fk_errors,
            'removed_sidecars': removed_sidecars,
            'target_size_bytes': int(st.st_size), 'target_mtime_ns': int(st.st_mtime_ns),
        })
        _write_report(report_path, report)
        return report
    except Exception as exc:
        report = _call('pg_to_sqlite_fail_report', {
            'report': report, 'exc_type': type(exc).__name__, 'exc_msg': str(exc),
        })
        _write_report(report_path, report)
        raise
    finally:
        _release_source_snapshot(source)
        if target is not None:
            target.close()


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--target', required=True, help='new SQLite file; must not already exist')
    parser.add_argument('--report', default='', help='JSON verification report (default: TARGET.report.json)')
    parser.add_argument(
        '--postgres-dsn-file', default=os.environ.get('TOFU_POSTGRES_DSN_FILE', ''),
        help='absolute TLS-verified external PostgreSQL DSN secret file; defaults to TOFU_POSTGRES_DSN_FILE')
    parser.add_argument('--connect-timeout', type=int, default=10)
    parser.add_argument('--batch-rows', type=int, default=10_000)
    parser.add_argument('--batch-bytes-mib', type=int, default=64)
    parser.add_argument('--table', dest='tables', action='append', default=[],
                        help='copy only this table (repeatable; smoke/testing only)')
    parser.add_argument(
        '--source-quiesced', action='store_true',
        help='maintenance-window assertion: all application writers are stopped; also requires '
             'PostgreSQL fresh sessions to have default_transaction_read_only=on at start and completion')
    return parser


def main(argv: Iterable[str] | None = None) -> int:
    args = _parser().parse_args(argv)
    try:
        _call('pg_to_sqlite_validate_cli', {
            'batch_rows': int(args.batch_rows), 'batch_bytes_mib': int(args.batch_bytes_mib),
            'postgres_dsn_file': args.postgres_dsn_file,
        })
    except ValueError as exc:
        raise SystemExit(str(exc)) from None
    with _migration_lock(args.target):
        report = migrate(args)
    print(json.dumps({
        'status': report['status'], 'target': report['target'], 'tables': len(report['tables']),
        'report': str(Path(args.report or (args.target + '.report.json')).resolve()),
    }, ensure_ascii=False, sort_keys=True))
    return 0


if __name__ == '__main__':
    sys.exit(main())
