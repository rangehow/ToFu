"""Bound and sanitize caller-controlled outbound provider headers (pure Rust)."""

from __future__ import annotations

from typing import Any, Mapping

from lib.tool_results import _rust_bridge

_FORBIDDEN_EXTRA_HEADERS = frozenset({
    "authorization",
    "x-api-key",
    "cookie",
    "set-cookie",
    "host",
    "content-length",
    "transfer-encoding",
    "proxy-authorization",
})
_MAX_EXTRA_HEADERS = 16
_MAX_HEADER_VALUE_LEN = 2048


def is_credential_header(name: str) -> bool:
    """Return True when a header name conventionally carries secret material."""
    return bool(
        _rust_bridge.call('prov_is_credential_header', {'name': str(name or '')})
    )


def split_header_secrecy(headers: Mapping[str, str]) -> tuple[dict[str, str], dict[str, str]]:
    """Split headers into (envelope, connection) buckets."""
    res = _rust_bridge.call(
        'prov_split_header_secrecy',
        {'headers': {str(k): str(v) for k, v in (headers or {}).items()}},
    )
    return dict(res['envelope']), dict(res['connection'])


def merge_header_layers(*layers: Mapping[str, str]) -> dict[str, str]:
    """Merge HTTP fields by ASCII-insensitive name; later layers win."""
    return dict(
        _rust_bridge.call(
            'prov_merge_header_layers',
            {'layers': [dict(layer) for layer in layers]},
            sanitize=True,
        )
    )


def sanitise_extra_headers(raw: Any) -> tuple[dict[str, str], str | None]:
    """Return normalized scalar headers or an actionable validation error."""
    if isinstance(raw, dict):
        for name in raw:
            if not isinstance(name, str) or not name.strip():
                return {}, "`extra_headers` keys must be non-empty strings"
    res = _rust_bridge.call(
        'prov_sanitise_extra_headers', {'raw': raw}, sanitize=True
    )
    return dict(res['clean']), res.get('error')


__all__ = [
    "is_credential_header",
    "merge_header_layers",
    "sanitise_extra_headers",
    "split_header_secrecy",
]
