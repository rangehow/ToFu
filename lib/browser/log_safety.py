"""Credential-safe projections for browser URLs and diagnostic text (Rust-backed)."""

from __future__ import annotations

from . import _rust_bridge


def url_for_log(value: object) -> str:
    """Return only a URL's HTTP(S) origin, never its bearer-capability parts."""
    return str(_rust_bridge.call('url_for_log', {'value': '' if value is None else str(value)}))


def text_for_log(value: object, *, max_chars: int = 240) -> str:
    """Scrub embedded HTTP(S) URLs and control characters, then bound text."""
    return str(_rust_bridge.call('text_for_log', {
        'value': '' if value is None else str(value),
        'max_chars': max(0, int(max_chars)),
    }))


__all__ = ['text_for_log', 'url_for_log']
