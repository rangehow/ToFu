"""MCP exposure policy: an MCP tool is reachable only through Tool Search (pure-Rust backed)."""

from __future__ import annotations

from collections.abc import Iterable
from typing import Any

from lib.mcp.types import MCP_TOOL_PREFIX  # noqa: F401
from lib.tools import _rust_bridge as _bridge
from lib.tools.contracts import tool_schema_name  # noqa: F401


def is_mcp_tool_name(name: Any) -> bool:
    return bool(_bridge.call('is_mcp_tool_name', {'name': name}, sanitize=True))


def without_mcp_tools(tools: Iterable[Any] | None) -> list[Any]:
    """Return ``tools`` without MCP schemas, preserving order and identity."""
    items = list(tools or ())
    if not items:
        return []
    kept = list(_bridge.call('without_mcp_tools', {'tools': items}, sanitize=True))
    out: list[Any] = []
    idx = 0
    for want in kept:
        while idx < len(items) and items[idx] != want:
            idx += 1
        if idx < len(items):
            out.append(items[idx])
            idx += 1
        else:
            out.append(want)
    return out


def without_mcp_names(names: Iterable[Any] | None) -> list[Any]:
    """Return ``names`` without MCP tool names, preserving order."""
    items = list(names or ())
    if not items:
        return []
    return list(_bridge.call('without_mcp_names', {'names': items}, sanitize=True))


def withholds_mcp_tools(authority: Iterable[Any] | None,
                        visible: Iterable[Any] | None = ()) -> bool:
    """Whether ``authority`` holds an MCP tool the ``visible`` schemas lack."""
    return bool(
        _bridge.call(
            'withholds_mcp_tools',
            {'authority': list(authority or ()), 'visible': list(visible or ())},
            sanitize=True,
        )
    )


__all__ = ['is_mcp_tool_name', 'withholds_mcp_tools', 'without_mcp_names',
           'without_mcp_tools']
