"""Bounded MCP wire validation shared by transient SDK and durable storage."""
from __future__ import annotations

from lib.storage_contracts.tool_errors import MCPDeclarationError
from lib.tool_results import _rust_bridge

MAX_DECLARATION_BYTES = 256 * 1024
MAX_DECLARATIONS = 128


def validate_definitions(definitions: list[dict]) -> list[dict]:
    """Detach a complete wire or reject it; never silently truncate schemas."""
    if not isinstance(definitions, list):
        raise MCPDeclarationError('MCP declaration count exceeds the bounded slot')
    try:
        return list(_rust_bridge.call('mcp_validate_declarations', {'definitions': definitions}))
    except (TypeError, ValueError, UnicodeEncodeError, RecursionError) as exc:
        if isinstance(exc, MCPDeclarationError):
            raise
        raise MCPDeclarationError('MCP declarations are not JSON') from exc
