"""Source-preserving, query-focused passages for ranking and tool context.

Authoritative implementation lives in ``rust/src/passages.rs``.
"""

from __future__ import annotations

import importlib

from tofu_search._rust_bridge import bridge as _rb

__all__ = ['select_relevant_passages']

_native = importlib.import_module('tofu_search._native_kernels').native


def select_relevant_passages(
    text: str,
    query: str,
    max_chars: int,
    *,
    chunk_chars: int = 1_200,
    include_lead: bool = False,
    fallback_edges: bool = False,
) -> str:
    """Pack diverse query evidence into a hard character budget, in source order."""
    if not text or max_chars <= 0:
        return ''
    return _rb.call('extract-html', {
        'action': 'select_passages',
        'text': text,
        'query': query or '',
        'max_chars': int(max_chars),
        'chunk_chars': int(chunk_chars),
        'include_lead': bool(include_lead),
        'fallback_edges': bool(fallback_edges),
    })


PYTHON_KERNELS = {'select_relevant_passages': select_relevant_passages}
if _native is not None:
    select_relevant_passages = _native.select_relevant_passages
