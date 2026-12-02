"""lib/llm_dispatch/discovery/_url.py — URL normalization + local-endpoint helpers (Rust-backed)."""

from __future__ import annotations

import os

from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import get_logger

logger = get_logger(__name__)

_CHAT_SUFFIXES = (
    '/responses',
    '/messages',
    '/chat/completions',
    '/completions',
    '/embeddings',
)

_LOCAL_CIDRS_CACHE = None


def _parse_local_cidrs() -> list[str]:
    """Parse ``TOFU_LOCAL_CIDRS`` (comma-separated CIDR list) via Rust."""
    raw = os.environ.get('TOFU_LOCAL_CIDRS', '').strip()
    if not raw:
        return []
    res = _bridge.call('url_parse_cidrs_csv', {'raw': raw})
    for tok in res.get('invalid') or ():
        logger.warning('[BrandDetect] Invalid TOFU_LOCAL_CIDRS entry %r', tok)
    return list(res.get('cidrs') or ())


def _local_cidrs() -> list:
    global _LOCAL_CIDRS_CACHE
    if _LOCAL_CIDRS_CACHE is None:
        _LOCAL_CIDRS_CACHE = _parse_local_cidrs()
    return _LOCAL_CIDRS_CACHE


def _cidr_strings() -> list[str]:
    return [str(net) for net in _local_cidrs()]


def normalize_base_url(url: str) -> str:
    if not url or not isinstance(url, str):
        return url
    return str(_bridge.call('url_normalize_base', {'url': url}))


def is_local_endpoint(base_url: str) -> bool:
    if not base_url or not isinstance(base_url, str):
        return False
    return bool(_bridge.call('url_is_local_endpoint', {
        'url': base_url,
        'cidrs': _cidr_strings(),
    }))


def is_raw_ip_host(base_url: str) -> bool:
    if not base_url or not isinstance(base_url, str):
        return False
    return bool(_bridge.call('url_is_raw_ip_host', {'url': base_url}))


def should_bypass_proxy(base_url: str) -> bool:
    if not base_url or not isinstance(base_url, str):
        return False
    return bool(_bridge.call('url_should_bypass_proxy', {
        'url': base_url,
        'cidrs': _cidr_strings(),
    }))
