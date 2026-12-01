"""URL-derived source hints shared by ranking and model-facing formatting.

Authoritative implementation lives in ``rust/src/authority.rs``.
"""

from __future__ import annotations

import functools
import importlib
from urllib.parse import urlsplit, urlunsplit

from tofu_search._rust_bridge import bridge as _rb

_native = importlib.import_module('tofu_search._native_kernels').native

__all__ = [
    'AUTHORITY_BOOST',
    'classify_authority',
    'authority_label',
    'brand_tokens',
    'host_brand_labels',
]

AUTHORITY_BOOST = {
    'query_match': 2.5,
    'reference_host': 1.2,
    'neutral': 0.0,
    'aggregator_hint': -1.5,
}

_LABEL = {
    'query_match': 'Unverified — query/host token match',
    'reference_host': 'Unverified — reference/documentation host heuristic',
    'neutral': '',
    'aggregator_hint': 'Unverified — aggregator-like domain name',
}


def _ascii_idna_url(url: str) -> str | None:
    """Convert non-ASCII hostname to punycode so Rust authority kernels handle IDN."""
    try:
        p = urlsplit(url)
        host = p.hostname
        if not host:
            return None
        ascii_host = host.rstrip('.').encode('idna').decode('ascii').lower()
        netloc = f'{ascii_host}:{p.port}' if p.port else ascii_host
        return urlunsplit((p.scheme, netloc, p.path, p.query, p.fragment))
    except (ValueError, UnicodeError):
        return None


def brand_tokens(text: str) -> set[str]:
    """Lowercase alphanumeric tokens of length >= 3 (query brand candidates)."""
    return set(_rb.call('authority', {'action': 'brand_tokens', 'text': text or ''}))


def host_brand_labels(url: str) -> set[str]:
    """Non-generic URL tokens for heuristic query matching and diversification."""
    if not isinstance(url, str) or not url:
        return set()
    res = _rb.call('authority', {'action': 'host_brand_labels', 'url': url})
    if res is None:
        ascii_url = _ascii_idna_url(url)
        if not ascii_url:
            return set()
        res = _rb.call('authority', {'action': 'host_brand_labels', 'url': ascii_url})
    return set(res or ())


def classify_authority(url: str, query: str = '') -> str:
    """Classify a URL hint without certifying page authority or ownership."""
    if not isinstance(url, str) or not url:
        return 'neutral'
    q = query if isinstance(query, str) else ''
    res = _rb.call('authority', {'action': 'classify_authority', 'url': url, 'query': q})
    if res is None:
        ascii_url = _ascii_idna_url(url)
        if not ascii_url:
            return 'neutral'
        res = _rb.call('authority', {'action': 'classify_authority', 'url': ascii_url, 'query': q})
    return res or 'neutral'


def authority_label(url: str, query: str = '') -> str:
    """Human-readable authority tag for format.py (empty string if neutral)."""
    return _LABEL[classify_authority(url, query)]


PYTHON_KERNELS = {
    'brand_tokens': brand_tokens,
    'host_brand_labels': host_brand_labels,
    'classify_authority': classify_authority,
}
if _native is not None:
    @functools.wraps(brand_tokens)
    def brand_tokens(text: str) -> set[str]:
        if type(text) is str or text is None:
            try:
                return _native.brand_tokens(text)
            except UnicodeEncodeError:
                pass
        return PYTHON_KERNELS['brand_tokens'](text)

    @functools.wraps(host_brand_labels)
    def host_brand_labels(url: str) -> set[str]:
        if type(url) is str:
            try:
                labels = _native.host_brand_labels(url)
            except UnicodeEncodeError:
                labels = None
            if labels is not None:
                return labels
        return PYTHON_KERNELS['host_brand_labels'](url)

    @functools.wraps(classify_authority)
    def classify_authority(url: str, query: str = '') -> str:
        if type(url) is str and type(query) is str:
            try:
                hint = _native.classify_authority(url, query)
            except UnicodeEncodeError:
                hint = None
            if hint is not None:
                return hint
        return PYTHON_KERNELS['classify_authority'](url, query)
