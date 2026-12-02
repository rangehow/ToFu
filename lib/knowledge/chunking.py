"""Structure-aware document chunking for the local knowledge base."""

from __future__ import annotations

from . import _rust_bridge


def chunk_document(text: str) -> list[dict]:
    """Return ordered, overlapping chunks with section/location metadata."""
    return _rust_bridge.call('knowledge_chunk_document', {'text': text or ''})


__all__ = ['chunk_document']
