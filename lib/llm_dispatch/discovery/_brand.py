"""lib/llm_dispatch/discovery/_brand.py — Provider brand / name auto-detection (Rust-backed)."""

from __future__ import annotations

from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import get_logger

from ._url import _cidr_strings

logger = get_logger(__name__)

# Retained as a compact compatibility reference; matching runs in Rust (`discovery_detect_brand`).
_DOMAIN_BRAND_MAP: list[tuple[str, str, str]] = []


def _detect_brand(base_url: str) -> tuple[str, str]:
    """Detect provider brand and display name from base URL hostname via Rust."""
    if not base_url:
        return ('generic', 'Custom Provider')
    res = _bridge.call('discovery_detect_brand', {
        'base_url': str(base_url),
        'cidrs': _cidr_strings(),
    })
    return (str(res[0]), str(res[1]))
