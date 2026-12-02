"""Pinned, bounded SQLite source reads for explicit Tofu-DB migration.

SQL identifier quoting, query-plan admission, and exact primary-key SQL
construction execute in pure Rust (`packages/tofu-storage-ops`).
"""

from __future__ import annotations

from collections.abc import Iterator, Sequence
from contextlib import contextmanager
from pathlib import Path
import sqlite3
from typing import Any
from urllib.parse import quote

from lib.storage._ops_rust_bridge import call as _ops_call
from lib.storage.generated_tofudb_migration import (
    MAX_KEY_COLUMNS,
    MAX_SOURCE_BATCH_ROWS,
    MAX_SOURCE_COLUMNS,
    MAX_SOURCE_CHUNK_BYTES,
    MAX_SOURCE_ROW_BYTES,
    MAX_SOURCE_TABLES,
    MAX_SOURCE_WIDE_ROW_BYTES,
)


def open_readonly_sqlite_authority(path: str | Path) -> sqlite3.Connection:
    """Open an existing SQLite authority with driver-level write denial."""
    resolved = Path(path).expanduser().resolve()
    if not resolved.is_file():
        raise FileNotFoundError(f'SQLite authority does not exist: {resolved}')
    connection = sqlite3.connect(
        f'file:{quote(str(resolved))}?mode=ro',
        uri=True, timeout=30, isolation_level=None, check_same_thread=False,
    )
    connection.row_factory = sqlite3.Row
    connection.execute('PRAGMA busy_timeout=30000')
    connection.execute('PRAGMA query_only=ON')
    return connection


class MigrationSourceError(ValueError):
    """Source shape, snapshot stability or materialization budget was rejected."""


class _DefaultCellBytes:
    """sqlite3.Blob subset for default-materialized cells of added columns."""

    def __init__(self, value: Any):
        self._data = value.encode('utf-8') if isinstance(value, str) else bytes(value)
        self._pos = 0

    def __len__(self) -> int:
        return len(self._data)

    def __enter__(self) -> '_DefaultCellBytes':
        return self

    def __exit__(self, *_: Any) -> None:
        self.close()

    def seek(self, offset: int, origin: int = 0) -> None:
        self._pos = offset if origin == 0 else (self._pos + offset if origin == 1 else len(self._data) + offset)

    def read(self, size: int = -1) -> bytes:
        end = len(self._data) if size < 0 else min(len(self._data), self._pos + size)
        chunk = self._data[self._pos:end]
        self._pos = end
        return chunk

    def close(self) -> None:
        self._pos = 0


def _map_source_error(error_type: str, message: str, _c: str | None = None, _d: Any = None) -> Exception | None:
    return MigrationSourceError(message) if error_type == 'MigrationSourceError' else None


def _src_call(op: str, payload: dict[str, Any]) -> Any:
    return _ops_call(op, payload, error_mapper=_map_source_error)


def _identifier(value: str) -> str:
    return str(_src_call('migration.source.quote_ident', {'value': value}))


def _row_bytes(row: Sequence[Any]) -> int:
    return sum(
        len(v.encode('utf-8')) if isinstance(v, str) else len(v) if isinstance(v, bytes) else 8
        for v in row
    )


def _scalar_keys_ok(values: Sequence[Any], *, allow_bytes: bool = False) -> bool:
    for v in values:
        if type(v) is int:
            if allow_bytes and not -(2**63) <= v <= 2**63 - 1:
                return False
        elif isinstance(v, str):
            continue
        elif allow_bytes and isinstance(v, bytes):
            continue
        else:
            return False
    return True


class SQLiteMigrationSource:
    """One stable source snapshot, yielding at most one admitted row at a time."""

    def __init__(self, path: Path, *, maximum_row_bytes: int = MAX_SOURCE_ROW_BYTES):
        if type(maximum_row_bytes) is not int or not 1 <= maximum_row_bytes <= MAX_SOURCE_WIDE_ROW_BYTES:
            raise MigrationSourceError('invalid migration row byte limit')
        path = Path(path)
        if not path.is_absolute():
            raise MigrationSourceError('migration source requires an absolute path')
        connection = open_readonly_sqlite_authority(path)
        self._connection = connection
        self._maximum_row_bytes = maximum_row_bytes
        self._closed = False
        self._columns_cache: dict[str, tuple[tuple[str, ...], tuple[str, ...]]] = {}
        self._plan_checked: set[str] = set()
        try:
            connection.setlimit(sqlite3.SQLITE_LIMIT_LENGTH, maximum_row_bytes + MAX_SOURCE_COLUMNS * 16)
            connection.execute(f'PRAGMA cache_size=-{MAX_SOURCE_ROW_BYTES // 1024}')
            connection.execute('PRAGMA mmap_size=0')
            connection.execute('PRAGMA temp_store=FILE')
            self._data_version = connection.execute('PRAGMA data_version').fetchone()[0]
            connection.execute('BEGIN')
            tables: list[str] = []
            for row in connection.execute(
                "SELECT name FROM sqlite_schema WHERE type='table' AND name NOT GLOB 'sqlite_*' ORDER BY name LIMIT ?",
                (MAX_SOURCE_TABLES + 1,),
            ):
                if len(tables) == MAX_SOURCE_TABLES:
                    raise MigrationSourceError('migration source table bound exceeded')
                _identifier(row[0])
                tables.append(row[0])
            self._tables = tuple(tables)
        except BaseException:
            connection.close()
            self._closed = True
            raise

    def __enter__(self) -> SQLiteMigrationSource:
        return self

    def __exit__(self, exception_type: Any, *_: Any) -> None:
        self.close(verify_unchanged=exception_type is None)

    def close(self, *, verify_unchanged: bool = True) -> None:
        if self._closed:
            return
        self._closed = True
        try:
            self._connection.rollback()
            if verify_unchanged and self._connection.execute('PRAGMA data_version').fetchone()[0] != self._data_version:
                raise MigrationSourceError('source changed during the pinned migration snapshot')
        finally:
            self._connection.close()

    @property
    def tables(self) -> tuple[str, ...]:
        return self._tables

    def _require_open_table(self, table: str) -> None:
        if self._closed:
            raise MigrationSourceError('migration source is closed')
        if table not in self._tables:
            raise MigrationSourceError('migration source table is unavailable')

    def _columns(self, table: str) -> tuple[tuple[str, ...], tuple[str, ...]]:
        self._require_open_table(table)
        cached = self._columns_cache.get(table)
        if cached is not None:
            return cached
        names: list[str] = []
        keys: list[tuple[int, str]] = []
        for row in self._connection.execute(f'PRAGMA table_info({_identifier(table)})'):
            if len(names) == MAX_SOURCE_COLUMNS:
                raise MigrationSourceError('migration source column bound exceeded')
            _identifier(row['name'])
            names.append(row['name'])
            if row['pk']:
                keys.append((row['pk'], row['name']))
        result = (tuple(names), tuple(name for _, name in sorted(keys)))
        self._columns_cache[table] = result
        return result

    def _require_query_plan(self, sql: str, parameters: Sequence[Any], *, require_search: bool = False) -> None:
        if sql in self._plan_checked:
            return
        plan = list(self._connection.execute('EXPLAIN QUERY PLAN ' + sql, parameters))
        _src_call('migration.source.check_query_plan', {
            'details': [row['detail'] for row in plan], 'require_search': require_search,
        })
        self._plan_checked.add(sql)

    def count_rows(self, table: str) -> int:
        self._require_open_table(table)
        return int(self._connection.execute(f'SELECT COUNT(*) FROM {_identifier(table)}').fetchone()[0])

    def table_columns(self, table: str) -> tuple[str, ...]:
        return self._columns(table)[0]

    def table_definition(self, table: str) -> dict[str, str]:
        self._columns(table)
        row = self._connection.execute("SELECT sql FROM sqlite_schema WHERE type='table' AND name=?", (table,)).fetchone()
        if row is None or not isinstance(row[0], str) or _row_bytes(row) > self._maximum_row_bytes:
            raise MigrationSourceError('invalid migration source table definition')
        cursor = self._connection.execute(f'PRAGMA table_list({_identifier(table)})')
        try:
            entries = cursor.fetchmany(2)
        finally:
            cursor.close()
        if len(entries) != 1 or entries[0]['schema'] != 'main':
            raise MigrationSourceError('ambiguous migration source table definition')
        return {'sql': row[0], 'kind': entries[0]['type']}

    def table_has_rows(self, table: str) -> bool:
        self._require_open_table(table)
        try:
            return self._connection.execute(f'SELECT 1 FROM {_identifier(table)} LIMIT 1').fetchone() is not None
        except sqlite3.Error:
            raise MigrationSourceError('SQLite source presence probe failed') from None

    def raw_archive_usage(self, owner_id: int, group: str | None = None):
        if self._closed or type(owner_id) is not int or owner_id <= 0:
            raise MigrationSourceError('invalid raw archive aggregate scope')
        if group not in (None, 'conversation_id', 'attempt_id'):
            raise MigrationSourceError('invalid raw archive aggregate grouping')
        if 'storage_raw_archives' not in self._tables:
            if group is None:
                yield {'count': 0, 'stored_bytes': 0}
            return
        fields = (group + ',') if group else ''
        sql = f'SELECT {fields}COUNT(*) AS count, COALESCE(SUM(stored_bytes),0) AS stored_bytes FROM storage_raw_archives WHERE user_id=?'
        if group:
            sql += f' GROUP BY {group} ORDER BY {group}'
        cursor = None
        try:
            cursor = self._connection.execute(sql, (owner_id,))
            for row in cursor:
                if any(type(row[k]) is not int or row[k] < 0 for k in ('count', 'stored_bytes')):
                    raise MigrationSourceError('raw archive aggregate exceeds integer bounds')
                yield dict(row)
        except sqlite3.Error:
            raise MigrationSourceError('SQLite raw archive aggregate read failed') from None
        finally:
            if cursor is not None:
                cursor.close()

    def billing_aggregate(self, user_id: str, ref_id: str | None = None) -> dict[str, int]:
        if self._closed or not isinstance(user_id, str) or not user_id:
            raise MigrationSourceError('invalid billing aggregate scope')
        if 'billing_ledger' not in self._tables:
            return {'count': 0, 'total_micro': 0} if ref_id is None else {'count': 0, 'held_micro': 0, 'last_reserve_ts': 0}
        if ref_id is None:
            sql = 'SELECT COUNT(*) AS count, COALESCE(SUM(amount_micro),0) AS total_micro FROM billing_ledger WHERE user_id=?'
            parameters: tuple[Any, ...] = (user_id,)
        else:
            if not isinstance(ref_id, str) or not ref_id:
                raise MigrationSourceError('invalid billing reserve scope')
            sql = ("SELECT COUNT(*) AS count, -COALESCE(SUM(amount_micro),0) AS held_micro, "
                   "COALESCE(MAX(CASE WHEN kind='reserve' THEN ts ELSE 0 END),0) AS last_reserve_ts "
                   "FROM billing_ledger WHERE user_id=? AND ref_id=? AND ref_type='reserve' "
                   "AND kind IN ('reserve','reserve_release')")
            parameters = (user_id, ref_id)
        try:
            self._require_query_plan(sql, parameters, require_search=True)
            row = self._connection.execute(sql, parameters).fetchone()
            if any(type(v) is not int for v in row):
                raise MigrationSourceError('billing aggregate is outside integer bounds')
            return dict(row)
        except sqlite3.Error:
            raise MigrationSourceError('SQLite billing aggregate read failed') from None

    def point(self, table: str, columns: Sequence[str], key_columns: Sequence[str], key: Sequence[str | int]) -> dict[str, Any] | None:
        declared, primary = self._columns(table)
        sql = str(_src_call('migration.source.build_point_sql', {
            'table': table, 'declared': list(declared), 'primary': list(primary),
            'key_columns': list(key_columns), 'columns': list(columns),
            'max_key_columns': MAX_KEY_COLUMNS, 'key_len': len(key),
            'key_types_ok': _scalar_keys_ok(key), 'key_bytes': _row_bytes(key),
            'max_row_bytes': self._maximum_row_bytes,
        }))
        try:
            row = self._connection.execute(sql, tuple(key)).fetchone()
            if row is None:
                return None
            if _row_bytes(row) > self._maximum_row_bytes:
                raise MigrationSourceError('migration source row exceeds its byte bound')
            return {c: row[c] for c in columns}
        except sqlite3.Error:
            raise MigrationSourceError('SQLite migration source lookup failed') from None

    def _digest_key_row(self, row: sqlite3.Row, columns: Sequence[str], key_column: str) -> dict[str, Any]:
        if _row_bytes(row) + 32 > self._maximum_row_bytes:
            raise MigrationSourceError('migration source row exceeds its byte bound')
        key = row[key_column]
        if not isinstance(key, bytes) or len(key) != 32:
            raise MigrationSourceError('migration source key is not a SHA-256 BLOB')
        return {c: key.hex() if c == key_column else row[c] for c in columns}

    def digest_key_point(self, table: str, columns: Sequence[str], key_column: str, key: str) -> dict[str, Any] | None:
        declared, primary = self._columns(table)
        sql = _src_call('migration.source.build_digest_sql', {
            'table': table, 'declared': list(declared), 'primary': list(primary),
            'columns': list(columns), 'key_column': key_column, 'mode': 'point',
            'key': key if isinstance(key, str) else None,
        })['sql']
        try:
            row = self._connection.execute(sql, (bytes.fromhex(key),)).fetchone()
            return None if row is None else self._digest_key_row(row, columns, key_column)
        except sqlite3.Error:
            raise MigrationSourceError('SQLite migration digest lookup failed') from None

    def digest_key_rows(
        self, table: str, columns: Sequence[str], key_column: str, *,
        after: str | None = None, batch_rows: int = MAX_SOURCE_BATCH_ROWS,
    ) -> Iterator[dict[str, Any]]:
        columns = tuple(columns)
        declared, primary = self._columns(table)
        built = _src_call('migration.source.build_digest_sql', {
            'table': table, 'declared': list(declared), 'primary': list(primary),
            'columns': list(columns), 'key_column': key_column, 'mode': 'scan',
            'after': after if isinstance(after, str) or after is None else 0,
            'batch_rows': batch_rows if type(batch_rows) is int else -1,
            'max_batch_rows': MAX_SOURCE_BATCH_ROWS,
        })
        previous = None if after is None else bytes.fromhex(after)
        while True:
            if self._closed:
                raise MigrationSourceError('migration source is closed')
            sql = built['initial_sql'] if previous is None else built['after_sql']
            parameters: tuple[Any, ...] = (batch_rows,) if previous is None else (previous, batch_rows)
            cursor = None
            try:
                self._require_query_plan(sql, parameters)
                cursor = self._connection.execute(sql, parameters)
                count = 0
                for row in cursor:
                    doc = self._digest_key_row(row, columns, key_column)
                    cur = row[key_column]
                    if previous is not None and cur <= previous:
                        raise MigrationSourceError('migration digest key did not advance')
                    previous, count = cur, count + 1
                    yield doc
                if count < batch_rows:
                    return
            except sqlite3.Error:
                raise MigrationSourceError('SQLite migration digest scan failed') from None
            finally:
                if cursor is not None:
                    cursor.close()

    @contextmanager
    def _open_blob(self, table: str, column: str, key_columns: Sequence[str], key: Sequence[Any]):
        declared, primary = self._columns(table)
        built = _src_call('migration.source.build_blob_sql', {
            'table': table, 'column': column, 'declared': list(declared), 'primary': list(primary),
            'key_columns': list(key_columns), 'max_key_columns': MAX_KEY_COLUMNS,
            'key_len': len(key), 'key_types_ok': _scalar_keys_ok(key),
            'key_bytes': _row_bytes(key), 'max_row_bytes': self._maximum_row_bytes,
        })
        try:
            found = self._connection.execute(built['probe_sql'], tuple(key)).fetchone()
            if found is None:
                raise MigrationSourceError('migration blob source row is missing')
            if type(found['blob_rowid']) is not int or found['value_type'] not in {'text', 'blob'}:
                raise MigrationSourceError('migration blob source value is not TEXT/BLOB')
            try:
                handle: Any = self._connection.blobopen(table, column, found['blob_rowid'], readonly=True)
            except sqlite3.Error as blob_error:
                if 'cannot open value of type null' not in str(blob_error):
                    raise
                row = self._connection.execute(built['default_sql'], tuple(key)).fetchone()
                if row is None or not isinstance(row[0], (str, bytes)):
                    raise MigrationSourceError('migration blob default materialization mismatch') from None
                handle = _DefaultCellBytes(row[0])
            with handle:
                yield handle
        except sqlite3.Error:
            raise MigrationSourceError('SQLite migration blob read failed') from None

    def cell_metadata(self, table: str, columns: Sequence[str], key_columns: Sequence[str], key: Sequence[str | int]) -> list[dict[str, Any]]:
        declared, primary = self._columns(table)
        sql = str(_src_call('migration.source.build_cell_metadata_sql', {
            'table': table, 'declared': list(declared), 'primary': list(primary),
            'key_columns': list(key_columns), 'columns': list(columns),
            'key_len': len(key), 'key_types_ok': _scalar_keys_ok(key),
            'key_bytes': _row_bytes(key), 'max_row_bytes': self._maximum_row_bytes,
        }))
        try:
            row = self._connection.execute(sql, tuple(key)).fetchone()
            if row is None:
                raise MigrationSourceError('cell metadata source row is missing')
            result: list[dict[str, Any]] = []
            for idx, col in enumerate(columns):
                kind = row[f't{idx}']
                if kind in ('text', 'blob'):
                    result.append({'type': kind, 'bytes': self.blob_size(table, col, primary, key)})
                elif kind in ('integer', 'real', 'null'):
                    result.append({'type': kind, 'value': row[f'v{idx}']})
                else:
                    raise MigrationSourceError('unsupported SQLite cell type')
            return result
        except sqlite3.Error:
            raise MigrationSourceError('SQLite migration cell metadata failed') from None

    def blob_slice(
        self, table: str, column: str, key_columns: Sequence[str], key: Sequence[str | int],
        *, offset: int, size: int, maximum_bytes: int,
    ) -> bytes:
        if (type(offset) is not int or offset < 0 or type(size) is not int
                or not 0 <= size <= min(MAX_SOURCE_CHUNK_BYTES, self._maximum_row_bytes)
                or type(maximum_bytes) is not int or not 0 <= maximum_bytes < 2**63):
            raise MigrationSourceError('invalid migration blob slice budget')
        with self._open_blob(table, column, key_columns, key) as blob:
            if len(blob) > maximum_bytes or offset + size > len(blob):
                raise MigrationSourceError('migration blob slice exceeds its domain byte budget')
            blob.seek(offset)
            value = blob.read(size)
            if len(value) != size:
                raise MigrationSourceError('migration blob slice was incomplete')
            return value

    def blob_size(self, table: str, column: str, key_columns: Sequence[str], key: Sequence[str | int]) -> int:
        with self._open_blob(table, column, key_columns, key) as blob:
            return len(blob)

    def blob_chunks(
        self, table: str, column: str, key_columns: Sequence[str], key: Sequence[str | int],
        *, maximum_bytes: int, chunk_bytes: int = MAX_SOURCE_CHUNK_BYTES,
    ) -> Iterator[bytes]:
        with self._open_blob(table, column, key_columns, key) as blob:
            if (type(maximum_bytes) is not int or not 0 <= maximum_bytes < 2**63
                    or type(chunk_bytes) is not int
                    or not 1 <= chunk_bytes <= min(MAX_SOURCE_CHUNK_BYTES, self._maximum_row_bytes)):
                raise MigrationSourceError('invalid migration blob byte budget')
            remaining = len(blob)
            if remaining > maximum_bytes:
                raise MigrationSourceError('migration blob exceeds its domain byte budget')
            while remaining:
                chunk = blob.read(min(chunk_bytes, remaining))
                if not chunk or len(chunk) > remaining:
                    raise MigrationSourceError('migration blob read was incomplete')
                remaining -= len(chunk)
                yield chunk

    def rows(
        self, table: str, columns: Sequence[str], key_columns: Sequence[str], *,
        after: Sequence[str | int] | None = None, batch_rows: int = MAX_SOURCE_BATCH_ROWS,
        key_prefix: Sequence[str | int] | None = None,
    ) -> Iterator[dict[str, Any]]:
        declared, primary = self._columns(table)
        columns, key_columns = tuple(columns), tuple(key_columns)
        prefix = () if key_prefix is None else tuple(key_prefix)
        built = _src_call('migration.source.build_rows_sql', {
            'table': table, 'declared': list(declared), 'primary': list(primary),
            'key_columns': list(key_columns), 'columns': list(columns),
            'max_key_columns': MAX_KEY_COLUMNS, 'max_batch_rows': MAX_SOURCE_BATCH_ROWS,
            'batch_rows': batch_rows if type(batch_rows) is int else -1,
            'max_row_bytes': self._maximum_row_bytes,
            'has_after': after is not None,
            'after_len': 0 if after is None else len(after),
            'after_types_ok': True if after is None else _scalar_keys_ok(after, allow_bytes=True),
            'after_bytes': 0 if after is None else _row_bytes(after),
            'has_prefix': key_prefix is not None,
            'prefix_len': len(prefix),
            'prefix_types_ok': True if key_prefix is None else _scalar_keys_ok(prefix, allow_bytes=True),
            'prefix_bytes': 0 if key_prefix is None else _row_bytes(prefix),
            'prefix_matches_after': after is None or tuple(after[:len(prefix)]) == prefix,
        })
        last = None if after is None else tuple(after)
        while True:
            sql = built['initial_sql'] if last is None else built['after_sql']
            parameters = (*prefix, batch_rows) if last is None else (*prefix, *last, batch_rows)
            try:
                self._require_query_plan(sql, parameters)
                cursor = self._connection.execute(sql, parameters)
                count = 0
                for row in cursor:
                    if _row_bytes(row) > self._maximum_row_bytes:
                        raise MigrationSourceError('migration source row exceeds its byte bound')
                    current = tuple(row[k] for k in key_columns)
                    if current == last or any(not isinstance(v, (str, bytes)) and type(v) is not int for v in current):
                        raise MigrationSourceError('migration primary key is nullable or unsupported')
                    count += 1
                    last = current
                    yield {c: row[c] for c in columns}
            except sqlite3.DataError:
                raise MigrationSourceError('migration source row exceeds SQLite admission') from None
            except sqlite3.Error:
                raise MigrationSourceError('SQLite migration source read failed') from None
            if count < batch_rows:
                return
