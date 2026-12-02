"""Project Brain legacy-table fold for the explicit native import.

Watch-intent folding and settled projection synthesis run in pure Rust
(`packages/tofu-storage-ops`).
"""

from __future__ import annotations

import time
from typing import Any, Iterator, Mapping

from lib.storage._ops_rust_bridge import call as _ops_call
from lib.storage.tofudb_migration.tofudb_migration_source import SQLiteMigrationSource

CONSUMED_TABLES: tuple[str, ...] = (
    'project_events',
    'project_tasks',
    'storage_board_tasks',
    'storage_watch_items',
    'storage_watch_responses',
    'storage_watch_runs',
)

_WATCH_ITEM_TABLE = 'storage_watch_items'
_WATCH_RESPONSE_TABLE = 'storage_watch_responses'
_WATCH_ITEM_COLUMNS = (
    'item_id', 'project_path', 'kind', 'text', 'status', 'created_by_conv',
    'created_at', 'updated_at', 'user_id',
)
_WATCH_RESPONSE_COLUMNS = ('item_id', 'sequence', 'response', 'trigger', 'ts')


def _latest_response(
    source: SQLiteMigrationSource, item_id: str,
) -> Mapping[str, Any] | None:
    best: Mapping[str, Any] | None = None
    for row in source.rows(
        _WATCH_RESPONSE_TABLE, _WATCH_RESPONSE_COLUMNS, ('item_id', 'sequence'),
        key_prefix=(item_id,), batch_rows=128,
    ):
        best = row
    return best


def fold_legacy_projections(
    source: SQLiteMigrationSource, *, now_ms: int | None = None,
) -> Iterator[dict[str, Any]]:
    if _WATCH_ITEM_TABLE not in source.tables:
        return
    timestamp = int(time.time() * 1000) if now_ms is None else int(now_ms)
    items = list(source.rows(
        _WATCH_ITEM_TABLE, _WATCH_ITEM_COLUMNS, ('item_id',), batch_rows=128,
    ))
    latest_responses: dict[str, dict[str, Any]] = {}
    if _WATCH_RESPONSE_TABLE in source.tables:
        for row in items:
            item_id = str(row.get('item_id') or '')[:128]
            if item_id and item_id not in latest_responses:
                resp = _latest_response(source, item_id)
                if resp is not None:
                    latest_responses[item_id] = dict(resp)
    docs = _ops_call(
        'migration.project_brain.fold',
        {'items': items, 'latest_responses': latest_responses, 'timestamp': timestamp},
    )
    yield from docs


def consumed_populated_tables(source: SQLiteMigrationSource) -> list[str]:
    return [
        name for name in CONSUMED_TABLES
        if name in source.tables and source.table_has_rows(name)
    ]
