"""Owner-scoped repository for bounded cost-experiment outcome scans.

Entry point: :func:`scan_cost_experiment_outcomes`. Bounds validation, cursor
advancement, deduplication, and ordering execute in pure Rust (``ce_repo_*``).
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib.error_envelope import _rust_bridge as _rb
from lib.storage.errors import StorageError

_SCAN_ROWS_PER_RPC = 256
_MAX_SOURCE_ROWS = 10_000


def _protocol_error(message: str) -> StorageError:
    return StorageError("database_protocol_error", message)


_rb.register_error_type(
    "CostExperimentStorageProtocolError",
    lambda _resp, msg: _protocol_error(msg),
)


def scan_cost_experiment_outcomes(
    *, user_id: int, completed_at_gte: int, experiment_id: str, limit: int,
    storage_client: Any | None = None,
) -> dict[str, Any]:
    """Return owner-visible outcomes without restarting a cold BLOB scan."""
    bounds = _rb.call(
        "ce_repo_validate_bounds",
        _rb.sanitize_json(
            {"user_id": user_id, "completed_at_gte": completed_at_gte,
             "experiment_id": experiment_id, "limit": limit},
            nonjson_as_null=False,
        ),
    )
    if storage_client is None:
        from lib.storage import get_storage_client
        storage_client = get_storage_client()

    cursor, scanned, invalid, source_capped = "", 0, 0, False
    all_rows: list[dict[str, Any]] = []
    next_query = bounds["next_query"]
    while next_query is not None:
        result = storage_client.query("task_results.cost_experiment_scan", next_query)
        is_mapping = isinstance(result, Mapping)
        step = _rb.call(
            "ce_repo_step_page",
            _rb.sanitize_json(
                {"bounds": bounds, "cursor": cursor, "scanned": scanned, "invalid": invalid,
                 "source_capped": source_capped, "result_is_mapping": is_mapping,
                 "result": dict(result) if is_mapping else None},
                nonjson_as_null=False,
            ),
        )
        all_rows.extend(step["valid_rows"])
        cursor, scanned, invalid = step["cursor"], step["scanned"], step["invalid"]
        source_capped = step["source_capped"]
        if step["done"]:
            break
        next_query = step["next_query"]

    return _rb.call("ce_repo_finalize_scan", {
        "rows": all_rows, "limit": bounds["limit"],
        "invalid": invalid, "scanned": scanned, "source_capped": source_capped,
    })


__all__ = ["scan_cost_experiment_outcomes"]
