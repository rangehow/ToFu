"""lib/openapi/_docs.py — Swagger UI / ReDoc embed pages (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)


def swagger_html(spec_url: str = '/api/openapi.json') -> str:
    """Return a single-file Swagger UI HTML page (CDN, no build step)."""
    return _tail_call('openapi.swagger_html', {'spec_url': spec_url})


def redoc_html(spec_url: str = '/api/openapi.json') -> str:
    """Return a single-file ReDoc HTML page."""
    return _tail_call('openapi.redoc_html', {'spec_url': spec_url})
