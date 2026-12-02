"""Explicit offline storage connections for migration and retention tools.

Retention SQL generation and portable archive DDL formatting run in pure Rust
(`packages/tofu-storage-ops`); live offline SQLite/PostgreSQL connection opening
stays here under `tests/meta/test_database_access_boundary.py`.
"""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from contextlib import contextmanager
from pathlib import Path
import sqlite3
from typing import Any
from urllib.parse import quote

from lib.storage._ops_rust_bridge import call as _ops_call
from lib.storage.preflight import ProjectLease
from lib.task_replay.task_event_contract import (
    STRUCTURAL_EVENT_TYPES,
    TASK_EVENT_STREAMING_RETENTION_MS,
    TASK_EVENT_STRUCTURAL_RETENTION_MS,
)


def open_readonly_sqlite_authority(path: str | Path) -> sqlite3.Connection:
    resolved = Path(path).expanduser().resolve()
    if not resolved.is_file():
        raise FileNotFoundError(f'SQLite authority does not exist: {resolved}')
    uri = f'file:{quote(str(resolved))}?mode=ro'
    connection = sqlite3.connect(
        uri, uri=True, timeout=30, isolation_level=None, check_same_thread=False,
    )
    connection.row_factory = sqlite3.Row
    connection.execute('PRAGMA busy_timeout=30000')
    connection.execute('PRAGMA query_only=ON')
    return connection


def open_sqlite_tool_connection(
    path: str | Path, *, writable: bool, lease: ProjectLease | None = None,
) -> sqlite3.Connection:
    if not writable:
        return open_readonly_sqlite_authority(path)
    if lease is None:
        raise RuntimeError('Writable SQLite tooling requires ProjectLease')
    resolved = lease.require_authority(path)
    uri = f'file:{quote(str(resolved))}?mode=rw'
    connection = sqlite3.connect(
        uri, uri=True, timeout=30, isolation_level=None, check_same_thread=False,
    )
    connection.row_factory = sqlite3.Row
    connection.execute('PRAGMA busy_timeout=30000')
    return connection


def open_sqlite_candidate_connection(
    path: str | Path, *, canonical_path: str | Path, writable: bool,
) -> sqlite3.Connection:
    resolved = Path(path).resolve()
    canonical = Path(canonical_path).resolve()
    if resolved == canonical:
        raise RuntimeError(
            f'refusing candidate connection to SQLite authority: {resolved}')
    mode = 'rw' if writable else 'ro'
    uri = f'file:{quote(str(resolved))}?mode={mode}'
    connection = sqlite3.connect(
        uri, uri=True, timeout=30, isolation_level=None, check_same_thread=False,
    )
    connection.row_factory = sqlite3.Row
    connection.execute('PRAGMA busy_timeout=30000')
    if not writable:
        connection.execute('PRAGMA query_only=ON')
    return connection


@contextmanager
def write_transaction(connection: sqlite3.Connection):
    if bool(getattr(connection, 'in_transaction', False)):
        raise RuntimeError('SQLite candidate already has an active transaction')
    connection.execute('BEGIN IMMEDIATE')
    try:
        yield connection
        connection.commit()
    except BaseException:
        connection.rollback()
        raise


def sqlite_transport_retention_candidate_queries(
    *,
    attempt_cutoff_ms: int,
    now_ms: int,
    aggregate: bool,
    last_settled_ms: int = -1,
    last_attempt_id: str = '',
) -> dict[str, dict[str, object]]:
    raw = _ops_call(
        'migration.offline.retention_queries',
        {
            'attempt_cutoff_ms': int(attempt_cutoff_ms),
            'now_ms': int(now_ms),
            'aggregate': bool(aggregate),
            'last_settled_ms': int(last_settled_ms),
            'last_attempt_id': str(last_attempt_id),
            'structural_event_types': sorted(STRUCTURAL_EVENT_TYPES),
            'streaming_retention_ms': int(TASK_EVENT_STREAMING_RETENTION_MS),
            'structural_retention_ms': int(TASK_EVENT_STRUCTURAL_RETENTION_MS),
        },
    )
    for item in raw.values():
        item['params'] = tuple(item['params'])
        if 'required_tables' in item:
            item['required_tables'] = tuple(item['required_tables'])
    return raw


def _quote_identifier(identifier: str) -> str:
    return '"' + str(identifier).replace('"', '""') + '"'


def create_portable_archive_table(
    connection: sqlite3.Connection,
    table: str,
    columns: Sequence[Mapping[str, Any]],
    *,
    derived_types: frozenset[str],
    type_map: Mapping[str, str],
) -> None:
    sql = _ops_call(
        'migration.offline.portable_table_ddl',
        {
            'table': table,
            'columns': [dict(c) for c in columns],
            'derived_types': list(derived_types),
            'type_map': dict(type_map),
        },
    )
    connection.execute(sql)


def add_portable_archive_column(
    connection: sqlite3.Connection,
    table: str,
    column: Mapping[str, Any],
    *,
    type_map: Mapping[str, str],
) -> None:
    sql = _ops_call(
        'migration.offline.portable_column_ddl',
        {'table': table, 'column': dict(column), 'type_map': dict(type_map)},
    )
    connection.execute(sql)


def suspend_nonunique_indexes(
    connection: sqlite3.Connection,
) -> list[tuple[str, str]]:
    indexes = [tuple(row) for row in connection.execute("""
        SELECT name, sql FROM sqlite_master
        WHERE type='index' AND sql IS NOT NULL
          AND upper(ltrim(sql)) NOT LIKE 'CREATE UNIQUE INDEX%'
        ORDER BY name
    """).fetchall()]
    with write_transaction(connection):
        for name, _ddl in indexes:
            connection.execute(f'DROP INDEX {_quote_identifier(name)}')
    return indexes


def restore_index(connection: sqlite3.Connection, ddl: str) -> None:
    with write_transaction(connection):
        connection.execute(ddl)


def open_postgres_tool_connection(dsn=None, **kwargs):
    import psycopg2

    return psycopg2.connect(dsn, **kwargs) if dsn is not None \
        else psycopg2.connect(**kwargs)


def release_postgres_tool_snapshot(connection) -> None:
    connection.rollback()


__all__ = [
    'add_portable_archive_column',
    'create_portable_archive_table',
    'open_postgres_tool_connection',
    'open_readonly_sqlite_authority',
    'open_sqlite_candidate_connection',
    'open_sqlite_tool_connection',
    'release_postgres_tool_snapshot',
    'restore_index',
    'sqlite_transport_retention_candidate_queries',
    'suspend_nonunique_indexes',
    'write_transaction',
]
