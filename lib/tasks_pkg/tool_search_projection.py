"""Pure Tool Search result-to-display projection shared by execution and replay.

The retained result JSON owns match/count/cursor data. These adapters produce
presentation only; they never query the catalog or grant execution authority.
"""
from __future__ import annotations

from typing import Any

from lib.tasks_pkg import _core_rust_bridge as _bridge


def tool_search_display_results(result: dict[str, Any]) -> list[dict[str, Any]]:
    """Project result JSON into the minimal catalog/availability card rows."""
    return _bridge.call('execution_and_rounds.tool_search_display_results', {
        'result': result,
    })


def tool_search_metadata(result: dict[str, Any]) -> dict[str, Any]:
    """Return the same count/pagination fields for rounds and live events."""
    return _bridge.call('execution_and_rounds.tool_search_metadata', {
        'result': result,
    })


def cached_tool_search_projection(content: Any) -> tuple[list[dict], dict] | None:
    """Decode a successful retained response, or require normal re-execution."""
    if not isinstance(content, str):
        return None
    res = _bridge.call('execution_and_rounds.cached_tool_search_projection', {
        'content': content,
    })
    if res is None:
        return None
    return res[0], res[1]
