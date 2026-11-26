"""Read this project's integration rows from the persisted SQL authority.

Responsibility: the proof read ``delivery.disposable_checkpoints`` needs when
the runtime storage client is unavailable. A standalone tool process has no
Sidecar attachment (the token and port are process-private), so it cannot ask
the live authority even when the authority is healthy; the durable SQLite file
still holds the same committed rows. This boundary reads them read-only through
``offline.resolve_readonly_sqlite_authority`` (live-lease locator, proven
fastpath lineage, or the classic path only when no shadow exists) and projects
them with the live operation's own ``integration.status`` SQL and documents
(``operation_domains.integration.status_documents``).

Entry point: ``readonly_status``. It never writes, never creates a database,
and fails closed: an authority that cannot be proven active, or a configured
backend other than SQLite, raises instead of guessing. Callers treat that as
"no evidence yet", never as "nothing recorded". Contract:
docs/modules/project_integration.md, "Stale residue never blocks a landing".
"""
from __future__ import annotations

import contextlib
from pathlib import Path
from typing import Any

from lib.storage_authority_sql.offline import (
    open_readonly_sqlite_authority,
    resolve_readonly_sqlite_authority,
)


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
    from lib.storage_authority_sql.operation_domains.integration import status_documents

    location = resolve_readonly_sqlite_authority(Path(data_dir))
    with contextlib.closing(open_readonly_sqlite_authority(location.path)) as connection:
        return status_documents(connection, user_id=user_id, project_root=str(project_root))


__all__ = ['readonly_status']
