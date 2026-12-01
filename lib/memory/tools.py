"""Provider-facing memory tool schemas backed by the Rust `tofu-memory` authority."""

from __future__ import annotations

from lib.memory import _rust_bridge as _rb

_SCHEMAS = _rb.call('schemas', {'action': 'all'})

CREATE_MEMORY_TOOL = _SCHEMAS['create_memory']
UPDATE_MEMORY_TOOL = _SCHEMAS['update_memory']
DELETE_MEMORY_TOOL = _SCHEMAS['delete_memory']
MERGE_MEMORY_TOOL = _SCHEMAS['merge_memories']
SEARCH_MEMORIES_TOOL = _SCHEMAS['search_memories']
ALL_MEMORY_TOOLS = [
    CREATE_MEMORY_TOOL, UPDATE_MEMORY_TOOL, DELETE_MEMORY_TOOL,
    MERGE_MEMORY_TOOL, SEARCH_MEMORIES_TOOL,
]
MEMORY_TOOL_NAMES = set(_SCHEMAS['tool_names'])

__all__ = [
    'ALL_MEMORY_TOOLS', 'MEMORY_TOOL_NAMES', 'CREATE_MEMORY_TOOL',
    'UPDATE_MEMORY_TOOL', 'DELETE_MEMORY_TOOL', 'MERGE_MEMORY_TOOL',
    'SEARCH_MEMORIES_TOOL',
]
