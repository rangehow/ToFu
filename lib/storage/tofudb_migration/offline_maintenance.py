"""Explicit offline storage connections for migration and retention tools.

Runtime application code never imports this module. Candidate databases must be
distinct from the declared authority. PostgreSQL connections are always
explicitly addressed and never trigger application backend discovery.
"""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from contextlib import contextmanager
from pathlib import Path
import sqlite3
from typing import Any
from urllib.parse import quote

from lib.storage.preflight import ProjectLease
from lib.task_replay.task_event_contract import (
    STRUCTURAL_EVENT_TYPES,
    TASK_EVENT_STREAMING_RETENTION_MS,
    TASK_EVENT_STRUCTURAL_RETENTION_MS,
)


def open_readonly_sqlite_authority(path: str | Path) -> sqlite3.Connection:
    """Open an existing SQLite authority with driver-level write denial."""
    resolved = Path(path).expanduser().resolve()
    if not resolved.is_file():
        raise FileNotFoundError(f'SQLite authority does not exist: {resolved}')
    uri = f'file:{quote(str(resolved))}?mode=ro'
    connection = sqlite3.connect(
        uri,
        uri=True,
        timeout=30,
        isolation_level=None,
        check_same_thread=False,
    )
    connection.row_factory = sqlite3.Row
    connection.execute('PRAGMA busy_timeout=30000')
    connection.execute('PRAGMA query_only=ON')
    return connection


def open_sqlite_tool_connection(
    path: str | Path,
    *,
    writable: bool,
    lease: ProjectLease | None = None,
) -> sqlite3.Connection:
    """Open one authority connection; writes require its acquired lease."""
    if not writable:
        return open_readonly_sqlite_authority(path)
    if lease is None:
        raise RuntimeError('Writable SQLite tooling requires ProjectLease')
    resolved = lease.require_authority(path)
    uri = f'file:{quote(str(resolved))}?mode=rw'
    connection = sqlite3.connect(
        uri, uri=True, timeout=30, isolation_level=None,
        check_same_thread=False)
    connection.row_factory = sqlite3.Row
    connection.execute('PRAGMA busy_timeout=30000')
    return connection


def open_sqlite_candidate_connection(
    path: str | Path,
    *,
    canonical_path: str | Path,
    writable: bool,
) -> sqlite3.Connection:
    """Open a migration candidate that is provably not the live authority."""
    resolved = Path(path).resolve()
    canonical = Path(canonical_path).resolve()
    if resolved == canonical:
        raise RuntimeError(
            f'refusing candidate connection to SQLite authority: {resolved}')
    mode = 'rw' if writable else 'ro'
    uri = f'file:{quote(str(resolved))}?mode={mode}'
    connection = sqlite3.connect(
        uri, uri=True, timeout=30, isolation_level=None,
        check_same_thread=False)
    connection.row_factory = sqlite3.Row
    connection.execute('PRAGMA busy_timeout=30000')
    if not writable:
        connection.execute('PRAGMA query_only=ON')
    return connection


@contextmanager
def write_transaction(connection: sqlite3.Connection):
    """Own one transaction on a disposable non-authority candidate."""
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
    """Build canonical Sidecar/legacy retention queries for inspect/delete."""
    structural_types = tuple(sorted(STRUCTURAL_EVENT_TYPES))
    placeholders = ','.join('?' for _ in structural_types)
    if aggregate:
        attempt_projection = (
            'count(*), COALESCE(sum('
            'length(CAST(old.payload AS BLOB))), 0)')
        task_projection = (
            'count(*), COALESCE(sum('
            'length(CAST(payload AS BLOB))), 0)')
        attempt_suffix = ''
        task_suffix = ''
    else:
        attempt_projection = (
            'old.rowid, length(CAST(old.payload AS BLOB))')
        task_projection = 'rowid, length(CAST(payload AS BLOB))'
        attempt_suffix = ' ORDER BY old.created_at, old.rowid LIMIT ?'
        task_suffix = ' ORDER BY ts_ms, rowid LIMIT ?'

    if aggregate:
        sidecar_sql = (
            'SELECT count(*), COALESCE(sum('
            'length(CAST(events.payload_json AS BLOB))), 0) '
            'FROM storage_attempt_events AS events '
            'JOIN storage_generation_attempts AS attempts '
            'ON attempts.attempt_id = events.attempt_id '
            "WHERE attempts.status NOT IN ('pending','running') "
            'AND attempts.settled_at IS NOT NULL '
            'AND attempts.settled_at < ? '
            'AND NOT EXISTS (SELECT 1 '
            'FROM storage_conversation_changes AS changes '
            'WHERE changes.attempt_id=attempts.attempt_id '
            'AND changes.attempt_sequence IS NOT NULL)'
        )
        sidecar_params = (int(attempt_cutoff_ms),)
    else:
        sidecar_sql = (
            'SELECT attempt_id, settled_at '
            'FROM storage_generation_attempts '
            "WHERE status NOT IN ('pending','running') "
            'AND settled_at IS NOT NULL AND settled_at < ? '
            'AND NOT EXISTS (SELECT 1 '
            'FROM storage_conversation_changes AS changes '
            'WHERE changes.attempt_id=storage_generation_attempts.attempt_id '
            'AND changes.attempt_sequence IS NOT NULL) '
            'AND (settled_at > ? OR '
            '(settled_at = ? AND attempt_id > ?)) '
            'ORDER BY settled_at, attempt_id LIMIT 64'
        )
        sidecar_params = (
            int(attempt_cutoff_ms),
            int(last_settled_ms),
            int(last_settled_ms),
            str(last_attempt_id),
        )

    return {
        'storage_attempt_events': {
            'table': 'storage_attempt_events',
            'required_tables': (
                'storage_attempt_events',
                'storage_generation_attempts',
                'storage_conversation_changes',
            ),
            'sql': sidecar_sql,
            'params': sidecar_params,
        },
        'attempt_events': {
            'table': 'attempt_events',
            'sql': (
                f'SELECT {attempt_projection} FROM attempt_events AS old '
                'WHERE old.created_at < ? AND EXISTS ('
                'SELECT 1 FROM attempt_events AS newer '
                'WHERE newer.attempt_id = old.attempt_id '
                'AND newer.seq > old.seq)'
                + attempt_suffix
            ),
            'params': (int(attempt_cutoff_ms),),
        },
        'task_events_streaming': {
            'table': 'task_events',
            'sql': (
                f'SELECT {task_projection} FROM task_events '
                f'WHERE ts_ms < ? AND type NOT IN ({placeholders})'
                + task_suffix
            ),
            'params': (
                int(now_ms) - TASK_EVENT_STREAMING_RETENTION_MS,
                *structural_types,
            ),
        },
        'task_events_structural': {
            'table': 'task_events',
            'sql': (
                f'SELECT {task_projection} FROM task_events '
                f'WHERE ts_ms < ? AND type IN ({placeholders})'
                + task_suffix
            ),
            'params': (
                int(now_ms) - TASK_EVENT_STRUCTURAL_RETENTION_MS,
                *structural_types,
            ),
        },
    }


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
    primary_key = [str(column['name']) for column in columns if column['pk']]
    definitions: list[str] = []
    for column in columns:
        source_type = str(column['udt_name'])
        if source_type in derived_types:
            continue
        definition = (
            f'{_quote_identifier(column["name"])} '
            f'{type_map.get(source_type, "TEXT")}')
        if not column['nullable']:
            definition += ' NOT NULL'
        definitions.append(definition)
    if primary_key:
        definitions.append(
            'PRIMARY KEY ('
            + ', '.join(_quote_identifier(name) for name in primary_key)
            + ')')
    connection.execute(
        f'CREATE TABLE {_quote_identifier(table)} ('
        + ', '.join(definitions) + ')')


def add_portable_archive_column(
    connection: sqlite3.Connection,
    table: str,
    column: Mapping[str, Any],
    *,
    type_map: Mapping[str, str],
) -> None:
    connection.execute(
        f'ALTER TABLE {_quote_identifier(table)} ADD COLUMN '
        f'{_quote_identifier(column["name"])} '
        f'{type_map.get(str(column["udt_name"]), "TEXT")}')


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
    """Open one explicitly configured PostgreSQL migration connection."""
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
