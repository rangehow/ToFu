"""Pure text projection used by the turn-native conversation search index.

Single-path Rust implementation via ``tofu-turn-lifecycle-cli``.
"""

from lib.conversations import _rust_bridge as _rb


def build_search_text(messages):
    """Extract plain text from messages list for full-text search indexing."""
    return _rb.invoke('search_title', 'build_search_text',
        messages=messages if isinstance(messages, (str, list)) else None,
    )


__all__ = ['build_search_text']
