"""Credential-free read-only SQLite authority discovery via Rust tofu-sql-authority."""

from __future__ import annotations

from dataclasses import dataclass
import json
import os
from pathlib import Path
import subprocess
from typing import Any

from lib.storage.supervisor import _resolve_sql_authority_binary


@dataclass(frozen=True, slots=True)
class SQLiteAuthorityLocation:
    """Credential-free result of read-only authority discovery."""

    path: Path
    source: str
    fastpath_active: bool


class SQLiteAuthorityDiscoveryError(RuntimeError):
    """Raised when no candidate can be proven authoritative."""


def resolve_readonly_sqlite_authority(
    data_dir: str | Path,
    *,
    explicit_path: str | Path | None = None,
    environ: Any = None,
) -> SQLiteAuthorityLocation:
    """Find the one SQLite file a diagnostic may safely call authoritative.

    Delegates fail-closed authority resolution to the compiled Rust
    ``tofu-sql-authority resolve-sqlite-authority`` subcommand.
    """
    binary = _resolve_sql_authority_binary()
    if binary is None:
        raise SQLiteAuthorityDiscoveryError(
            'SQLite authority discovery requires the compiled Rust '
            'tofu-sql-authority binary; build packages/tofu-sql-authority '
            'or place tofu-sql-authority on PATH')
    argv = [binary, 'resolve-sqlite-authority', '--json']
    if explicit_path is not None:
        argv.extend(['--db', str(Path(explicit_path).expanduser())])
    else:
        argv.extend(['--data-dir', str(Path(data_dir).expanduser())])
    child_env = dict(environ) if environ is not None else os.environ.copy()
    completed = subprocess.run(
        argv,
        env=child_env,
        capture_output=True,
        text=True,
        check=False,
    )
    if completed.returncode != 0:
        raw = completed.stderr.strip() or completed.stdout.strip()
        error_kind = ''
        message = raw
        try:
            payload = json.loads(raw)
            if isinstance(payload, dict):
                error_kind = str(payload.get('error') or '')
                if payload.get('message'):
                    message = str(payload['message'])
        except ValueError:
            pass
        if error_kind == 'FileNotFoundError':
            raise FileNotFoundError(message or 'SQLite authority does not exist')
        raise SQLiteAuthorityDiscoveryError(
            message or 'SQLite authority discovery failed')
    try:
        parsed = json.loads(completed.stdout)
    except ValueError as exc:
        raise SQLiteAuthorityDiscoveryError(
            f'invalid JSON from tofu-sql-authority resolve-sqlite-authority: {exc}'
        ) from exc
    if not isinstance(parsed, dict) or not parsed.get('path'):
        raise SQLiteAuthorityDiscoveryError(
            'unexpected response from tofu-sql-authority resolve-sqlite-authority')
    return SQLiteAuthorityLocation(
        path=Path(str(parsed['path'])),
        source=str(parsed.get('source') or ''),
        fastpath_active=bool(parsed.get('fastpath_active')),
    )


__all__ = [
    'SQLiteAuthorityDiscoveryError',
    'SQLiteAuthorityLocation',
    'resolve_readonly_sqlite_authority',
]
