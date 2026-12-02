"""Admit only engine-owned retired FTS index state after archiving its inputs.

Exact DDL and virtual/shadow layout verification runs in pure Rust
(`packages/tofu-storage-ops`).
"""

from __future__ import annotations

from lib.storage._ops_rust_bridge import call as _ops_call

POLICY = 'fts5-internal-index-with-archived-content-and-config'
_TABLES = (
    'conversations_fts',
    'conversations_fts_config',
    'conversations_fts_content',
    'conversations_fts_data',
    'conversations_fts_docsize',
    'conversations_fts_idx',
)


def verified_retired_search(source, plan):
    """Return rebuild evidence only for this exact archived-input FTS layout."""
    if not set(_TABLES).issubset(source.tables):
        return {}
    definitions = {name: source.table_definition(name) for name in _TABLES}
    return _ops_call(
        'migration.search.verify',
        {'plan': dict(plan), 'definitions': definitions},
    )
