"""Retired transport logs and reconstructible projections need no row copy.

Classification and event-read-guard witness verification run in pure Rust
(`packages/tofu-storage-ops`).
"""

from __future__ import annotations

from lib.storage._ops_rust_bridge import call as _ops_call

RETIRED_TRANSPORT_POLICY = (
    'retired-ttl-bounded-transport-log;no-live-writer;superseded-by-mapped-successor-stream'
)
_GUARD_COLUMNS = ('task_id', 'source_id', 'append_version', 'prune_version')


def verified_retired_transport(source, plan) -> dict:
    """Return rebuild evidence for dead legacy logs superseded by a live stream."""
    return _ops_call(
        'migration.transport.verify_retired',
        {'plan': dict(plan), 'source_tables': list(source.tables)},
    )


def verified_reconstructible_projections(source, plan) -> dict:
    """Return rebuild evidence for projections derivable from durable turns."""
    guard_payload = None
    if 'storage_event_read_guards' in source.tables:
        schema_valid = (
            source.table_columns('storage_event_read_guards') == _GUARD_COLUMNS
            and source.table_definition('storage_event_read_guards')['kind'] == 'table'
        )
        rows = (
            list(source.rows('storage_event_read_guards', _GUARD_COLUMNS, ('task_id',)))
            if schema_valid else []
        )
        guard_payload = {'schema_valid': schema_valid, 'rows': rows}
    ckpt = 'storage_turn_projection_checkpoints'
    ckpt_has_rows = source.table_has_rows(ckpt) if ckpt in source.tables else True
    return _ops_call(
        'migration.transport.verify_projections',
        {
            'plan': dict(plan),
            'source_tables': list(source.tables),
            'event_read_guards': guard_payload,
            'checkpoint_has_rows': ckpt_has_rows,
        },
    )
