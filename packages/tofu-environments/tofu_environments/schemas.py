"""Provider-neutral tool schemas shared by native compatibility and MCP adapters."""
from __future__ import annotations
from . import _ops_rust_bridge as _ops_bridge


def tool_schemas():
    return _ops_bridge.call("environments.tool_schemas", {})
