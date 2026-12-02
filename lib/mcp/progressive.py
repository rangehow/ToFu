"""Retired progressive MCP wrappers: historical search/read/write calls."""

from __future__ import annotations

from typing import Any

from lib.log import get_logger
from lib.tool_results import _rust_bridge

logger = get_logger(__name__)

MCP_SEARCH_TOOL_NAME = 'search_mcp_tools'
MCP_READ_TOOL_NAME = 'call_mcp_read_tool'
MCP_WRITE_TOOL_NAME = 'call_mcp_write_tool'
MCP_PROGRESSIVE_TOOL_NAMES = frozenset({
    MCP_SEARCH_TOOL_NAME,
    MCP_READ_TOOL_NAME,
    MCP_WRITE_TOOL_NAME,
})

_MAX_SEARCH_RESULTS = 8
_SEARCH_MAX_RESULT_CHARS = 24_000
_SCHEMA_DESC_MAX = 180


def search_mcp_catalog(bridge, query: str, *, server: str = '',
                       limit: int = 5) -> str:
    """Search enabled MCP definitions and return bounded schema-rich JSON."""
    defs = bridge.get_openai_tool_defs() if (query or '').strip() else []
    safety = bridge.get_tool_safety() if (query or '').strip() else {}
    page = _rust_bridge.call('mcp_progressive_search', {
        'defs': defs,
        'safety': safety,
        'query': query,
        'server': server,
        'limit': limit,
        'max_result_chars': int(_SEARCH_MAX_RESULT_CHARS),
    }, strict=False)
    model_text = str(page['text'])
    canonical = page.get('canonical')
    if canonical is not None:
        from lib.tools.result_value import (
            CapturedToolResult, ResultPart, TrustedResultText,
        )
        return TrustedResultText(
            model_text,
            source_omitted=True,
            canonical=CapturedToolResult(
                (ResultPart('text', str(canonical)),),
                source_coverage='complete',
                retention_coverage='complete',
            ),
        )
    return model_text


def _compact_mcp_schema(schema: Any, *, depth: int = 0) -> dict[str, Any]:
    """Project a callable JSON schema without unbounded contract prose."""
    return dict(_rust_bridge.call('mcp_compact_schema', {
        'schema': schema,
        'depth': int(depth),
    }, strict=False))


def call_progressive_mcp(bridge, wrapper_name: str,
                         namespaced_name: str, arguments: Any, *, invoke=None) -> str:
    """Validate a progressive wrapper's safety class, then call the MCP tool."""
    name = str(namespaced_name or '').strip()
    args_is_dict = isinstance(arguments, dict)
    info = bridge.get_tool_info(name) if (args_is_dict and name) else None
    check = _rust_bridge.call('mcp_progressive_validate_call', {
        'wrapper_name': str(wrapper_name or ''),
        'namespaced_name': name,
        'arguments_is_dict': args_is_dict,
        'info_present': info is not None,
        'read_only_hint': bool((info or {}).get('read_only_hint', False)),
    })
    if check.get('refused') is not None:
        return str(check['refused'])
    return (invoke or bridge.call_tool)(str(check['name']), arguments)
