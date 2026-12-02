# HOT_PATH
"""Endpoint / header helpers for the outbound Anthropic Messages adapter (Rust-backed)."""

from lib.llm._rust_bridge import call as _rust_call
from lib.log import get_logger

logger = get_logger(__name__)

ANTHROPIC_VERSION = '2023-06-01'


def anthropic_messages_url(base_url: str) -> str:
    """Resolve the Messages endpoint from a provider base URL."""
    return _rust_call("anthropic_messages_url", {"base_url": base_url or ""})


def anthropic_headers(api_key: str, extra_headers: dict = None) -> dict:
    """Build Anthropic auth headers."""
    return _rust_call("anthropic_headers", {
        "api_key": api_key or "",
        "extra_headers": extra_headers,
    })
