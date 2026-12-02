"""Shared Rust ``tofu-sql-authority`` test harness and contract helpers.

Replaces direct imports of the retired Python ``lib.storage_authority_sql``
package in cross-domain tests. Live SQL operations run through the compiled
Rust ``tofu-sql-authority`` binary via ``StorageSupervisor`` / ``StorageClient``;
schema and catalog metadata come from ``contracts/sql_authority_schema_v1.json``
and ``contracts/storage_operations_v1.json``.
"""

from __future__ import annotations

from contextlib import contextmanager
from dataclasses import dataclass
import fcntl
import os
from pathlib import Path
import re
import sqlite3
import subprocess
from typing import Any, Iterator

import orjson
import pytest

from lib.storage import StorageSupervisor
from lib.storage.protocol import validate_finite_json_numbers
from lib.storage.supervisor import _resolve_sql_authority_binary
from lib.storage.tofudb_migration.codecs import (
    JsonBytes,
    encode_projection_for_storage,
    load_json_document,
)
from lib.storage.tofudb_migration.sql_schema import (
    REGISTRY_VERSION,
    SCHEMA_VERSION,
    init_sqlite_schema,
    load_operation_catalog,
    load_schema_contract,
)

REPOSITORY_ROOT = Path(__file__).resolve().parents[2]
_JSONDOC_RE = re.compile(r'\bJSONDOC\b')
_ADD_COL_RE = re.compile(
    r'^\s*ALTER\s+TABLE\s+([A-Za-z_][A-Za-z0-9_]*)\s+ADD\s+COLUMN\s+([A-Za-z_][A-Za-z0-9_]*)',
    re.IGNORECASE,
)


@dataclass(frozen=True, slots=True)
class OperationSpec:
    name: str
    domain: str
    kind: str
    receipt_required: bool
    receipt_when_true: str | None = None
    transaction_timeout_s: float | None = None


_CACHED_RUST_BINARY: Path | None = None


def _sql_authority_newest_source_mtime() -> float:
    crate_dir = REPOSITORY_ROOT / 'packages' / 'tofu-sql-authority'
    newest = 0.0
    for rel in ('Cargo.toml', 'Cargo.lock'):
        candidate = crate_dir / rel
        if candidate.is_file():
            newest = max(newest, candidate.stat().st_mtime)
    src_dir = crate_dir / 'src'
    if src_dir.is_dir():
        for path in src_dir.rglob('*.rs'):
            newest = max(newest, path.stat().st_mtime)
    return newest


def _binary_is_fresh(path: Path, newest_source_mtime: float) -> bool:
    if not path.is_file() or not os.access(path, os.X_OK):
        return False
    if newest_source_mtime <= 0.0:
        return True
    try:
        return path.stat().st_mtime >= newest_source_mtime
    except OSError:
        return False


def _git_common_checkout_binary() -> Path | None:
    try:
        completed = subprocess.run(
            ['git', 'rev-parse', '--path-format=absolute', '--git-common-dir'],
            cwd=REPOSITORY_ROOT,
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
    except OSError:
        return None
    if completed.returncode != 0:
        return None
    common = completed.stdout.strip()
    if not common:
        return None
    name = 'tofu-sql-authority.exe' if os.name == 'nt' else 'tofu-sql-authority'
    return Path(common).parent / 'packages' / 'tofu-sql-authority' / 'target' / 'release' / name


def _build_checkout_binary() -> Path | None:
    crate_dir = REPOSITORY_ROOT / 'packages' / 'tofu-sql-authority'
    if not (crate_dir / 'Cargo.toml').is_file():
        return None
    name = 'tofu-sql-authority.exe' if os.name == 'nt' else 'tofu-sql-authority'
    target_dir = crate_dir / 'target'
    target_dir.mkdir(parents=True, exist_ok=True)
    lock_path = target_dir / '.tofu-sql-authority-build.lock'
    built = target_dir / 'release' / name
    newest = _sql_authority_newest_source_mtime()
    with lock_path.open('a+', encoding='utf-8') as lock_file:
        fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX)
        try:
            if _binary_is_fresh(built, newest):
                return built.resolve()
            completed = subprocess.run(
                [
                    'cargo', 'build', '--locked', '--offline',
                    '--release', '--bin', 'tofu-sql-authority',
                ],
                cwd=crate_dir,
                capture_output=True,
                text=True,
                timeout=600,
                check=False,
            )
            if completed.returncode != 0 or not built.is_file():
                return None
            return built.resolve()
        finally:
            fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)


def rust_authority_binary(*, skip_if_missing: bool = False) -> Path:
    """Return an up-to-date compiled Rust ``tofu-sql-authority`` binary.

    Resolution order:
      1. explicit ``TOFU_TEST_SQL_AUTHORITY_BIN`` override;
      2. fresh binary from ``_resolve_sql_authority_binary()`` (this checkout's
         release build or ``PATH``);
      3. fresh release binary from the git common checkout (worktree sibling);
      4. one-time locked ``cargo build --locked --offline --release`` inside
         ``packages/tofu-sql-authority`` so fresh worktrees (e.g. Green Spine)
         always have an up-to-date binary supporting ``init-sqlite`` and
         ``settle-source``.
    """
    global _CACHED_RUST_BINARY
    explicit = os.environ.get('TOFU_TEST_SQL_AUTHORITY_BIN', '').strip()
    if explicit:
        path = Path(explicit).expanduser().resolve()
        if not path.is_file() or not os.access(path, os.X_OK):
            pytest.fail(f'TOFU_TEST_SQL_AUTHORITY_BIN={explicit} is not an executable file')
        return path
    newest = _sql_authority_newest_source_mtime()
    if _CACHED_RUST_BINARY is not None and _binary_is_fresh(_CACHED_RUST_BINARY, newest):
        return _CACHED_RUST_BINARY
    candidates: list[Path] = []
    resolved = _resolve_sql_authority_binary()
    if resolved:
        candidates.append(Path(resolved).resolve())
    common = _git_common_checkout_binary()
    if common is not None:
        candidates.append(common.resolve())
    for candidate in candidates:
        if _binary_is_fresh(candidate, newest):
            _CACHED_RUST_BINARY = candidate
            return candidate
    built = _build_checkout_binary()
    if built is not None:
        _CACHED_RUST_BINARY = built
        return built
    for candidate in candidates:
        if candidate.is_file() and os.access(candidate, os.X_OK):
            _CACHED_RUST_BINARY = candidate
            return candidate
    msg = (
        'Compiled Rust tofu-sql-authority binary not found; build '
        'packages/tofu-sql-authority or set TOFU_TEST_SQL_AUTHORITY_BIN'
    )
    if skip_if_missing:
        pytest.skip(msg)
    pytest.fail(msg)


@contextmanager
def rust_sql_authority(
    root: Path,
    *,
    backend: str = 'sqlite',
    startup_timeout: float = 60.0,
) -> Iterator[StorageSupervisor]:
    """Start an isolated Rust ``tofu-sql-authority`` via ``StorageSupervisor``."""
    binary = rust_authority_binary()
    cmd: tuple[str, ...] = (
        (str(binary), '--backend', 'postgres', '--root', str(root))
        if backend == 'postgres'
        else (str(binary), '--root', str(root))
    )
    supervisor = StorageSupervisor(
        project_root=root,
        backend=backend,
        startup_timeout=startup_timeout,
        sql_authority_command=cmd,
    )
    supervisor.start()
    try:
        yield supervisor
    finally:
        supervisor.stop()


def init_sqlite_db(path: Path) -> int:
    """Initialize a SQLite file on disk using the Rust ``init-sqlite`` CLI."""
    return init_sqlite_schema(path, binary=rust_authority_binary())


def _sqlite_table_columns(conn: sqlite3.Connection, table: str) -> set[str]:
    rows = conn.execute(f'PRAGMA table_info("{table}")').fetchall()
    return {str(row[1]) for row in rows}


def _statement_already_applied(conn: sqlite3.Connection, statement: str) -> bool:
    match = _ADD_COL_RE.match(statement)
    if not match:
        return False
    table, column = match.group(1), match.group(2)
    return column in _sqlite_table_columns(conn, table)


def apply_schema_contract_sqlite(conn: sqlite3.Connection) -> int:
    """Apply ``contracts/sql_authority_schema_v1.json`` to an open sqlite3 connection."""
    doc = load_schema_contract()
    target_version = int(doc['schemaVersion'])
    migrations = {int(k): list(v) for k, v in doc['migrations'].items()}

    def render(sql: str) -> str:
        return _JSONDOC_RE.sub('TEXT', sql)

    for sql in doc['tables']:
        conn.execute(render(sql))
    row = conn.execute(
        'SELECT meta_value FROM storage_meta WHERE meta_key = ?',
        ('schema_version',),
    ).fetchone()
    current = int(row[0]) if row is not None else None
    if current is None:
        for stmt in migrations.get(64, ()):
            if not _statement_already_applied(conn, stmt):
                conn.execute(render(stmt))
        conn.execute(
            'INSERT INTO storage_meta(meta_key, meta_value) VALUES (?, ?)',
            ('schema_version', str(target_version)),
        )
    elif current < target_version:
        for version in range(current + 1, target_version + 1):
            for stmt in migrations.get(version, ()):
                if not _statement_already_applied(conn, stmt):
                    conn.execute(render(stmt))
        conn.execute(
            'UPDATE storage_meta SET meta_value = ? WHERE meta_key = ?',
            (str(target_version), 'schema_version'),
        )
    for sql in doc['chunkSchema']:
        conn.execute(render(sql))
    for sql in doc['postMigrationIndexes']:
        conn.execute(sql)
    return target_version


def operation_catalog() -> dict[str, OperationSpec]:
    """Return every storage.v1 operation spec keyed by name from the JSON contract."""
    catalog = load_operation_catalog()
    specs: dict[str, OperationSpec] = {}
    for entry in catalog['operations']:
        specs[entry['name']] = OperationSpec(
            name=entry['name'],
            domain=entry['domain'],
            kind=entry['kind'],
            receipt_required=bool(entry['receiptRequired']),
            receipt_when_true=entry.get('receiptWhenTrue'),
            transaction_timeout_s=entry.get('transactionTimeoutSeconds'),
        )
    return specs


def operations_for_domain(domain: str) -> dict[str, OperationSpec]:
    """Return all storage.v1 operation specs belonging to ``domain``."""
    return {
        name: spec
        for name, spec in operation_catalog().items()
        if spec.domain == domain
    }


def resolve_operation_contract(operation: str) -> OperationSpec | None:
    """Return one operation contract from ``contracts/storage_operations_v1.json``."""
    return operation_catalog().get(operation)


def dump_json_doc(value: Any) -> bytes:
    """Serialize one JSONDOC payload identically to the SQL authority."""
    from lib.storage.errors import StorageError
    from lib.storage.tofudb_migration.codecs import ProjectionCodecError

    validate_finite_json_numbers(value)
    try:
        encoded = encode_projection_for_storage(value)
    except ProjectionCodecError as exc:
        raise StorageError('database_protocol_error', str(exc)) from exc
    return JsonBytes(orjson.dumps(encoded, option=orjson.OPT_SORT_KEYS))


def load_json_doc(value: Any) -> Any:
    """Deserialize one JSONDOC payload identically to the SQL authority."""
    return load_json_document(value)


__all__ = [
    'OperationSpec',
    'REGISTRY_VERSION',
    'REPOSITORY_ROOT',
    'SCHEMA_VERSION',
    'apply_schema_contract_sqlite',
    'dump_json_doc',
    'init_sqlite_db',
    'load_json_doc',
    'operation_catalog',
    'operations_for_domain',
    'resolve_operation_contract',
    'rust_authority_binary',
    'rust_sql_authority',
]
