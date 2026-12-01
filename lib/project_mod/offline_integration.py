"""Read this project's integration rows from the persisted SQL authority.

Responsibility: the proof read ``delivery.disposable_checkpoints`` needs when
the runtime storage client is unavailable. A standalone tool process has no
Sidecar attachment (the token and port are process-private), so it cannot ask
the live authority even when the authority is healthy; the durable SQLite file
still holds the same committed rows. When the Rust ``tofu-sql-authority``
binary is present, this boundary delegates to ``tofu-sql-authority
integration-status`` (same fail-closed read-only authority discovery and live
``integration.status`` SQL/document projection without importing
``lib.storage_authority_sql``). When the Rust binary is absent, it falls back
to ``lib.storage_authority_sql.offline`` and ``status_documents``.

Entry point: ``readonly_status``. It never writes, never creates a database,
and fails closed: an authority that cannot be proven active, or a configured
backend other than SQLite, raises instead of guessing. Callers treat that as
"no evidence yet", never as "nothing recorded". Contract:
docs/modules/project_integration.md, "Stale residue never blocks a landing".
"""
from __future__ import annotations

import contextlib
import json
from pathlib import Path
import subprocess
from typing import Any


def _rust_readonly_status(
    rust_binary: str,
    project_root: str,
    *,
    user_id: int,
    data_dir: Path,
) -> dict[str, Any]:
    if isinstance(user_id, bool) or not isinstance(user_id, int) or user_id < 1:
        raise ValueError('user_id must be a positive integer')
    completed = subprocess.run(
        [
            rust_binary,
            'integration-status',
            '--data-dir',
            str(data_dir),
            '--project-root',
            str(project_root),
            '--user-id',
            str(user_id),
            '--json',
        ],
        capture_output=True,
        text=True,
        check=False,
        timeout=30,
    )
    if completed.returncode != 0:
        error_kind = ''
        message = ''
        raw_err = (completed.stderr or '').strip()
        if raw_err:
            try:
                parsed = json.loads(raw_err)
            except ValueError:
                parsed = None
            if isinstance(parsed, dict):
                error_kind = str(parsed.get('error') or '')
                message = str(parsed.get('message') or '')
        diagnostic = message or raw_err or 'tofu-sql-authority integration-status failed'
        if error_kind == 'FileNotFoundError':
            raise FileNotFoundError(diagnostic)
        raise RuntimeError(diagnostic)
    payload = json.loads(completed.stdout)
    if (not isinstance(payload, dict)
            or not isinstance(payload.get('rows'), list)
            or not isinstance(payload.get('events'), list)):
        raise RuntimeError('invalid integration-status response from tofu-sql-authority')
    return payload


def readonly_status(
    project_root: str,
    *,
    user_id: int,
    data_dir: str | Path,
) -> dict[str, Any]:
    """``integration.status`` documents read from the persisted authority.

    The caller supplies the writable data root: resolution is an application
    concern, while this package stays free of runtime configuration. The live
    Sidecar may keep writing while this runs; SQLite WAL answers a consistent
    committed snapshot, and ``query_only`` denies every write at the driver.
    """
    from lib.storage.supervisor import _resolve_sql_authority_binary

    resolved_data_dir = Path(data_dir)
    rust_binary = _resolve_sql_authority_binary()
    if rust_binary is not None:
        return _rust_readonly_status(
            rust_binary,
            str(project_root),
            user_id=user_id,
            data_dir=resolved_data_dir,
        )

    from lib.storage_authority_sql.offline import (
        open_readonly_sqlite_authority,
        resolve_readonly_sqlite_authority,
    )
    from lib.storage_authority_sql.operation_domains.integration import status_documents

    location = resolve_readonly_sqlite_authority(resolved_data_dir)
    with contextlib.closing(open_readonly_sqlite_authority(location.path)) as connection:
        return status_documents(connection, user_id=user_id, project_root=str(project_root))


__all__ = ['readonly_status']
