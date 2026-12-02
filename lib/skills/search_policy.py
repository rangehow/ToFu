"""Pure bounded query recovery shared by online discovery (Rust-backed)."""

from __future__ import annotations

from lib.knowledge import _rust_bridge as _rb


def words(value: str) -> list[str]:
    return list(_rb.call('skills_search_words', {'value': value}, sanitize=True))


def fallback_queries(query: str) -> list[str]:
    """At most two anchors, only for multi-concept queries (four+ words)."""
    return list(_rb.call('skills_search_fallback_queries', {'query': query}, sanitize=True))


def prefix_only_match(query: str, candidate: dict) -> bool:
    return bool(_rb.call(
        'skills_search_prefix_only_match',
        {'query': query, 'candidate': candidate},
        sanitize=True,
    ))
