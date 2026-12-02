"""Admission semantics for source-engine metadata retained as migration history.

Policy definitions and row validation run in pure Rust (`packages/tofu-storage-ops`).
"""

from __future__ import annotations

from typing import Any

from lib.storage._ops_rust_bridge import call as _ops_call

_META_SPEC: dict[str, Any] | None = None


def _spec() -> dict[str, Any]:
    global _META_SPEC
    if _META_SPEC is None:
        _META_SPEC = _ops_call('migration.metadata.policy')
    return _META_SPEC


def __getattr__(name: str) -> Any:
    if name == 'TABLE':
        val = _spec()['table']
        globals()['TABLE'] = val
        return val
    if name == 'POLICY':
        val = _spec()['policy']
        globals()['POLICY'] = val
        return val
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


def validate_metadata(row: dict[str, Any]) -> None:
    from lib.storage.tofudb_migration.sql_schema import SCHEMA_VERSION

    _ops_call(
        'migration.metadata.validate',
        {
            'meta_key': row['meta_key'],
            'meta_value': row['meta_value'],
            'schema_version': SCHEMA_VERSION,
        },
    )
