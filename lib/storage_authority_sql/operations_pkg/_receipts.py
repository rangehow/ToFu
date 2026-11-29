"""Owner-scoped command receipt retention.

Responsibility: delete command receipts whose commit time is older than the
declared exactly-once horizon. Receipts are idempotency state for replaying an
acknowledged command; once the corresponding attempt/sync replay window is
gone, retaining the receipt has no reader and only grows the authority. This
operation is age-bounded, naturally idempotent, and never creates a receipt of
its own.

Entry point: ``_command_receipt_prune``, dispatched by the backend-neutral
operation catalog for ``command.receipt.prune``. The SQL authority stores one
row per command key in ``storage_command_receipts_v2``; the native authority
owns the equivalent owner-scoped receipt family.
"""

from __future__ import annotations

from typing import Any, Mapping

from ._common import _integer


def _command_receipt_prune(session: Any, payload: Mapping[str, Any]) -> Any:
    created_before = _integer(payload, "created_before_ms", minimum=1)
    limit = _integer(
        payload, "limit", default=1000, minimum=1, maximum=20_000)
    rows = session.fetch_all(
        "DELETE FROM storage_command_receipts_v2 "
        "WHERE command_key IN ("
        "SELECT command_key FROM storage_command_receipts_v2 "
        "WHERE committed_at_ms < ? ORDER BY committed_at_ms LIMIT ?) "
        "RETURNING command_key",
        (created_before, limit),
    )
    deleted = len(rows)
    remaining = session.fetch_all(
        "SELECT 1 FROM storage_command_receipts_v2 "
        "WHERE committed_at_ms < ? LIMIT 1",
        (created_before,),
    )
    return {"deleted": deleted, "has_more": bool(remaining)}
