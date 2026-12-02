"""Read-only source-table coverage gate for the explicit native import CLI.

Coverage verdict assembly runs in pure Rust (`packages/tofu-storage-ops`).
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
from typing import Any, Mapping

from lib.storage._ops_rust_bridge import call as _ops_call
from lib.storage.tofudb_migration.tofudb_migration_source import SQLiteMigrationSource


def source_table_coverage(
    source: SQLiteMigrationSource, plan: Mapping[str, Any],
) -> dict[str, Any]:
    mapped = {table['name'] for domain in plan['domains'] for table in domain['tables']}
    mirrors: dict[str, Any] = {}
    mirror_error = False
    if (plan.get('retiredTradingMirrorPolicy') == 'exact-current-plugin-rows'
            and {'storage_plugin_manifests', 'storage_plugin_rows'}.issubset(mapped)):
        from lib.storage.tofudb_migration.tofudb_migration_mirrors import verified_trading_mirrors
        try:
            mirrors = verified_trading_mirrors(source)
        except (ValueError, TypeError, KeyError, AttributeError):
            mirror_error = True
    observations = [
        {'table': name, 'mapped': name in mapped, 'populated': source.table_has_rows(name)}
        for name in source.tables
    ]
    from lib.storage.tofudb_migration.tofudb_migration_search import verified_retired_search
    rebuild_error = False
    try:
        rebuilds = verified_retired_search(source, plan)
    except (ValueError, TypeError, KeyError, AttributeError):
        rebuilds = {}
        rebuild_error = True
    try:
        from lib.storage.tofudb_migration.tofudb_migration_transport import (
            verified_reconstructible_projections,
            verified_retired_transport,
        )
        rebuilds.update(verified_retired_transport(source, plan))
        rebuilds.update(verified_reconstructible_projections(source, plan))
    except (ValueError, TypeError, KeyError, AttributeError):
        rebuild_error = True
    legacy_fold, legacy_fold_error = _verified_legacy_project_brain_fold(source, plan)
    return _ops_call(
        'migration.coverage.verdict',
        {
            'plan_id': plan['id'],
            'observations': observations,
            'mirrors': mirrors,
            'mirror_error': mirror_error,
            'rebuilds': rebuilds,
            'rebuild_error': rebuild_error,
            'legacy_fold': legacy_fold,
            'legacy_fold_error': legacy_fold_error,
        },
    )


def _verified_legacy_project_brain_fold(
    source: SQLiteMigrationSource, plan: Mapping[str, Any],
) -> tuple[dict[str, Any], bool]:
    policy = plan.get('legacyProjectBrainCutoverPolicy')
    if not isinstance(policy, Mapping):
        return {}, False
    consumed = policy.get('consumedTables')
    if (not isinstance(consumed, list) or not consumed
            or any(not isinstance(name, str) for name in consumed)):
        return {}, True
    try:
        from lib.storage.tofudb_migration import tofudb_migration_project_brain as fold
        if tuple(consumed) != tuple(fold.CONSUMED_TABLES):
            return {}, True
        documents = list(fold.fold_legacy_projections(source))
        owned = fold.consumed_populated_tables(source)
    except (ValueError, TypeError, KeyError, AttributeError):
        return {}, True
    watch_bearing = {'storage_watch_items', 'storage_watch_responses'}
    carried_watch = sum(len(doc['projection']['watch']) for doc in documents)
    return {
        name: (
            {'carriedWatchItems': carried_watch, 'foldedProjections': len(documents)}
            if name in watch_bearing
            else {'disposition': 'execution-history-dropped-by-cutover'}
        )
        for name in owned
    }, False


def main(argv: list[str] | None = None) -> int:
    from lib.storage.tofudb_migration.tofudb_migration_import import PLAN

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--source', required=True, type=Path)
    args = parser.parse_args(argv)
    with SQLiteMigrationSource(args.source) as source:
        result = source_table_coverage(source, PLAN)
    print(json.dumps(result, sort_keys=True))
    return 0 if result['sourceTableCoverageComplete'] else 2


if __name__ == '__main__':
    raise SystemExit(main())
