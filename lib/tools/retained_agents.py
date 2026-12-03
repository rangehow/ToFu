"""Static model-facing contracts for durable, reusable Swarm identities (pure-Rust backed)."""

from lib.tools import _rust_bridge as _bridge

_CATALOG = _bridge.call('tool_catalog_static', {'module': 'retained_agents'})

MANAGE_AGENTS_TOOL = _CATALOG['manage_agents']
LIST_AGENTS_TOOL = _CATALOG['list_agents']
del _CATALOG


__all__ = ['MANAGE_AGENTS_TOOL', 'LIST_AGENTS_TOOL']
