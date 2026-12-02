"""lib/llm/responses_outbound/_url.py — Responses API endpoint URL (Rust-backed)."""

from lib.llm._rust_bridge import call as _rust_call
from lib.log import get_logger

logger = get_logger(__name__)

__all__ = ['responses_url']


def responses_url(base_url: str) -> str:
    """Return the Responses API endpoint for a provider base URL."""
    return _rust_call("responses_url", {"base_url": base_url or ""})
