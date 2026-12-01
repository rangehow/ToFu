"""System prompt injection and memory context hint backed by Rust `tofu-memory`."""

from __future__ import annotations

from lib.memory import _rust_bridge as _rb
from lib.memory.storage import has_eligible_memories

_INSTRUCTIONS = _rb.call('schemas', {'action': 'instructions'})
MEMORY_ACCUMULATION_INSTRUCTIONS: str = _INSTRUCTIONS['full']
MEMORY_ACCUMULATION_INSTRUCTIONS_COMPACT: str = _INSTRUCTIONS['compact']
_MEMORY_CONTEXT_HINT: str = _INSTRUCTIONS['context_hint']

__all__ = [
    'MEMORY_ACCUMULATION_INSTRUCTIONS',
    'MEMORY_ACCUMULATION_INSTRUCTIONS_COMPACT',
    'build_memory_context',
]


def build_memory_context(
    project_path=None,
    extra_paths=None,
    *,
    known_available: bool | None = None,
):
    """Build a minimal cache-stable memory hint for injection, or None when empty."""
    available = known_available
    if available is None:
        available = has_eligible_memories(project_path, extra_paths=extra_paths)
    return _MEMORY_CONTEXT_HINT if available else None
