"""Prove retired trading rows are duplicated in the mapped plugin authority.

Manifest parsing, row canonical hashing, and multiset comparison run in pure
Rust (`packages/tofu-storage-ops`).
"""

from __future__ import annotations

import json
from typing import Any

from lib.storage._ops_rust_bridge import call as _ops_call
from lib.storage.tofudb_migration.tofudb_migration_source import SQLiteMigrationSource

_MAX_ROWS = 50_000
_MAX_OPERATIONS = 256


def verified_trading_mirrors(source: SQLiteMigrationSource) -> dict[str, Any]:
    """Return evidence only for complete, equal legacy/current row multisets."""
    required = {'storage_plugin_manifests', 'storage_plugin_rows'}
    if not required.issubset(source.tables):
        return {}
    manifest_row = source.point(
        'storage_plugin_manifests', ['manifest_json'], ['namespace'], ['tofu.trading']
    )
    if manifest_row is None:
        return {}
    manifest = json.loads(manifest_row['manifest_json'])
    declarations = _ops_call(
        'migration.mirrors.parse_declarations',
        {'manifest': manifest, 'max_operations': _MAX_OPERATIONS},
    )
    if not declarations:
        return {}
    keys = ['namespace', 'table_name', 'row_key']
    plugin_rows: list[Any] = []
    rows = source.rows(
        'storage_plugin_rows', keys + ['document_json'], keys,
        key_prefix=['tofu.trading', 'rows'],
    )
    try:
        for count, row in enumerate(rows, 1):
            if count > _MAX_ROWS:
                raise ValueError('trading mirror row budget exceeded')
            plugin_rows.append(json.loads(row['document_json']))
    finally:
        rows.close()
    legacy_tables: dict[str, list[dict[str, Any]]] = {}
    total_rows = 0
    for name, declaration in declarations.items():
        if name not in source.tables:
            continue
        columns = source.table_columns(name)
        if set(columns) != set(declaration.get('legacy_columns', [])):
            continue
        collected: list[dict[str, Any]] = []
        rows = source.rows(name, columns, declaration.get('legacy_order_by', []))
        try:
            for row in rows:
                total_rows += 1
                if total_rows > _MAX_ROWS:
                    raise ValueError('trading mirror row budget exceeded')
                collected.append(dict(row))
        finally:
            rows.close()
        legacy_tables[name] = collected
    return _ops_call(
        'migration.mirrors.verify',
        {
            'manifest': manifest,
            'max_operations': _MAX_OPERATIONS,
            'plugin_rows': plugin_rows,
            'legacy_tables': legacy_tables,
        },
    )
