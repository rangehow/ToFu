"""Shared user-intent vocabulary for built-in capability discovery (pure-Rust backed)."""
from __future__ import annotations

from lib.tools import _rust_bridge as _bridge

CAPABILITY_SEARCH_CONCEPTS: dict[str, tuple[str, ...]] = {
    group: tuple(concepts)
    for group, concepts in _bridge.call('capability_search_concepts', {}).items()
}


def route_capability_aliases(group: str) -> tuple[str, ...]:
    """Return substring-safe aliases for one request-router group."""
    return tuple(_bridge.call('route_capability_aliases', {'group': str(group)}))


__all__ = ['CAPABILITY_SEARCH_CONCEPTS', 'route_capability_aliases']
