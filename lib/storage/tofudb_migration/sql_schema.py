"""SQL authority schema contract reader and Rust CLI maintenance bridge.

Reads ``contracts/sql_authority_schema_v1.json`` directly and invokes the
compiled Rust ``tofu-sql-authority`` binary for authoritative SQLite/PostgreSQL
offline operations (``init-sqlite``, ``settle-source``, ``pg-migrate``).
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
from typing import Any

from lib.storage.supervisor import _resolve_sql_authority_binary

_REPO_ROOT = Path(__file__).resolve().parents[3]
SCHEMA_CONTRACT_PATH = _REPO_ROOT / 'contracts' / 'sql_authority_schema_v1.json'
OPERATION_CATALOG_PATH = _REPO_ROOT / 'contracts' / 'storage_operations_v1.json'


def load_schema_contract() -> dict[str, Any]:
    """Load the authored SQL authority schema contract JSON."""
    return json.loads(SCHEMA_CONTRACT_PATH.read_text(encoding='utf-8'))


def load_operation_catalog() -> dict[str, Any]:
    """Load the authored storage operation catalog JSON."""
    return json.loads(OPERATION_CATALOG_PATH.read_text(encoding='utf-8'))


SCHEMA_VERSION: int = int(load_schema_contract()['schemaVersion'])
REGISTRY_VERSION: int = int(load_operation_catalog()['sourceRegistryVersion'])


def run_sql_authority_cli(
    args: list[str],
    *,
    timeout: float = 600.0,
    environ: dict[str, str] | None = None,
    binary: str | Path | None = None,
) -> dict[str, Any]:
    """Run one compiled Rust ``tofu-sql-authority`` CLI subcommand (``--json``)."""
    resolved = str(binary) if binary is not None else _resolve_sql_authority_binary()
    if not resolved:
        raise RuntimeError(
            'SQL storage authority CLI requires the compiled Rust '
            'tofu-sql-authority binary; build packages/tofu-sql-authority '
            'or place tofu-sql-authority on PATH'
        )
    env = dict(environ) if environ is not None else os.environ.copy()
    completed = subprocess.run(
        [resolved, *args, '--json'],
        env=env,
        capture_output=True,
        text=True,
        timeout=timeout,
        check=False,
    )
    if completed.returncode != 0:
        raw = completed.stderr.strip() or completed.stdout.strip()
        message = raw
        try:
            payload = json.loads(raw)
            if isinstance(payload, dict) and payload.get('message'):
                message = str(payload['message'])
        except ValueError:
            pass
        raise RuntimeError(
            message or f'tofu-sql-authority {args[0] if args else ""} failed rc={completed.returncode}'
        )
    parsed = json.loads(completed.stdout)
    if not isinstance(parsed, dict):
        raise RuntimeError('unexpected JSON output from tofu-sql-authority')
    return parsed


def init_sqlite_schema(
    db_path: str | Path,
    *,
    timeout: float = 600.0,
    binary: str | Path | None = None,
) -> int:
    """Initialize a SQLite database file with the canonical Rust schema."""
    result = run_sql_authority_cli(
        ['init-sqlite', '--db', str(db_path)],
        timeout=timeout,
        binary=binary,
    )
    return int(result['schema_version'])


def migrate_external_postgres(
    dsn: str,
    *,
    timeout: float = 600.0,
    binary: str | Path | None = None,
) -> int:
    """Migrate an external PostgreSQL database using Rust tofu-sql-authority."""
    result = run_sql_authority_cli(
        ['pg-migrate', '--dsn', dsn],
        timeout=timeout,
        binary=binary,
    )
    return int(result['schema_version'])


__all__ = [
    'OPERATION_CATALOG_PATH',
    'REGISTRY_VERSION',
    'SCHEMA_CONTRACT_PATH',
    'SCHEMA_VERSION',
    'init_sqlite_schema',
    'load_operation_catalog',
    'load_schema_contract',
    'migrate_external_postgres',
    'run_sql_authority_cli',
]
