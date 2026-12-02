"""lib/model_info/catalog_supply.py — which provider-catalog rows are usable supply.

Thin single-path delegation to the pure-Rust ``tofu-mcp-and-tooling-cli``
engine via :mod:`lib.tool_results._rust_bridge`.
"""

from __future__ import annotations

from typing import Any, Iterable

from lib.tool_results import _rust_bridge

CHAT_FACES = frozenset({
    'chat-completions', 'chat_completions', 'chat.completions',
    'completions', 'responses', 'messages',
})
NON_CHAT_FACES = frozenset({
    'systemone', 'embeddings', 'embedding', 'images', 'image-generations',
    'images-generations', 'image_generation', 'audio', 'speech',
    'transcriptions', 'rerank', 'reranking', 'moderations',
})
NON_CHAT_TYPES = frozenset({
    'embedding', 'embeddings', 'rerank', 'reranking', 'decision',
    'image', 'image_generation', 'video', 'audio', 'transcription', 'tts',
})


def row_is_chat_supply(row: Any) -> bool:
    """True when one discovered catalog row may serve chat on its access."""
    return bool(
        _rust_bridge.call('mi_row_is_chat_supply', {'row': row}, sanitize=True)
    )


def eligible_catalog_rows(rows: Iterable[Any]) -> list[dict]:
    """The chat-usable subset of one provider listing, order preserved."""
    return list(
        _rust_bridge.call(
            'mi_eligible_catalog_rows', {'rows': list(rows)}, sanitize=True
        )
    )


def declares_chat_supply(row: Any) -> bool:
    """True when one catalog row POSITIVELY declares itself as chat supply."""
    return bool(
        _rust_bridge.call('mi_declares_chat_supply', {'row': row}, sanitize=True)
    )


__all__ = [
    'CHAT_FACES', 'NON_CHAT_FACES', 'NON_CHAT_TYPES',
    'declares_chat_supply', 'eligible_catalog_rows', 'row_is_chat_supply',
]
