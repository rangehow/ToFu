# HOT_PATH
"""Display formatting helpers: frontend result rows + vertical SSE/LLM rendering (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)


def _format_fetch_display(item, _short_url=None) -> dict:
    """Build the display dict (frontend result row) for one fetch item."""
    return dict(
        _rust_bridge.call(
            'handlers.format_fetch_display', {'item': item}, sanitize=True
        )
    )


def _format_search_display_for_results(results) -> list[dict]:
    """Strip ``full_content`` from raw search results for frontend display."""
    return list(
        _rust_bridge.call(
            'handlers.format_search_display_for_results',
            {'results': list(results or ())},
            sanitize=True,
        )
    )


def _vertical_to_sse_payload(vertical_result) -> dict | None:
    """Normalize a vertical record into the structured field the frontend renders."""
    if not vertical_result or not isinstance(vertical_result, dict):
        return None
    return _rust_bridge.call(
        'handlers.vertical_to_sse_payload',
        {'vertical_result': vertical_result},
        sanitize=True,
    )


def _vertical_header_for_llm(vertical_result) -> str:
    """Render the markdown block prepended to the tool response for the LLM."""
    if not vertical_result:
        return ''
    return str(
        _rust_bridge.call(
            'handlers.vertical_header_for_llm',
            {'vertical_result': vertical_result},
            sanitize=True,
        )
    )
