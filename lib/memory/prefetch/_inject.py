"""Render selected memory evidence for Context Composer (Rust-backed)."""
from __future__ import annotations

from lib.memory import _rust_bridge as _rb
from lib.memory.prefetch._config import PREFETCH_MAX_BYTES, PREFETCH_MAX_TOKENS

_RELEVANT_MEMORIES_TAG = '<relevant_memories>'


def _trust_line(memory: dict) -> str:
    return _rb.call('prefetch', {'action': 'trust_line', 'memory': memory})


def _render_relevant_memories_block(selected_memories: list[dict], *,
                                    openers: frozenset[str] | set[str]) -> str:
    return _rb.call('prefetch', {
        'action': 'render_block',
        'selected_memories': list(selected_memories),
        'openers': sorted(openers),
        'max_bytes': PREFETCH_MAX_BYTES,
        'max_tokens': PREFETCH_MAX_TOKENS,
    })


__all__ = ['_RELEVANT_MEMORIES_TAG', '_render_relevant_memories_block']
