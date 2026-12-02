"""Project task-owned MCP declarations onto the live server schemas."""
from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib.mcp.types import MCP_TOOL_PREFIX
from lib.tool_results import _rust_bridge


def _function(tool: Any) -> Mapping[str, Any] | None:
    function = tool.get('function') if isinstance(tool, Mapping) else None
    return function if isinstance(function, Mapping) else None


def project_live_mcp_schemas(
    bridge: Any,
    catalog: list[dict[str, Any]],
    documents: Mapping[str, Any],
) -> tuple[list[dict[str, Any]], dict[str, Any]] | None:
    """Return ``(catalog, documents)`` on the live schemas, or None if current."""
    live_by_name: dict[str, Any] = {}
    for tool in catalog:
        fn = _function(tool)
        name = str((fn or {}).get('name') or '')
        if name.startswith(MCP_TOOL_PREFIX) and name not in live_by_name:
            info = bridge.get_tool_info(name)
            if info is not None:
                live_by_name[name] = info
    if not live_by_name:
        return None
    res = _rust_bridge.call('mcp_project_live_schemas', {
        'catalog': catalog,
        'documents': dict(documents),
        'live_by_name': live_by_name,
    }, strict=False)
    if not res.get('changed'):
        return None
    return list(res['catalog']), dict(res['documents'])
