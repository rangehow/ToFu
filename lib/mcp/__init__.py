"""lib/mcp/ — MCP (Model Context Protocol) bridge package.

Bridges external MCP servers (e.g. ClawHub tools, community tools) into Tofu's
tool system.  MCP tools are translated to OpenAI function-calling format so the
LLM can discover and invoke them alongside native Tofu tools.

Sub-modules:
  client      — Owner bridge registry (``get_bridge``), launcher/install helpers, errors
  rust_host   — Python binding to ``tofu-mcp-host`` (``packages/tofu-mcp``, sole MCP client)
  config      — Persistent config read/write for MCP server definitions
  types       — Shared type definitions and constants

Architecture:
  MCP Server (stdio / Streamable HTTP)
       ↕  JSON-RPC 2.0 (rmcp)
  tofu-mcp-host (packages/tofu-mcp) ←→ RustMCPBridge (lib/mcp/rust_host.py)
       ↕  translate to OpenAI function-calling format
  ToolRegistry (lib/tasks_pkg/executor/_registry.py)
       ↕
  LLM (function-calling)

Usage::

    from lib.mcp import get_bridge

    bridge = get_bridge(owner_user_id)
    bridge.connect_all()                    # connect to all configured servers
    tools = bridge.get_openai_tool_defs()   # → list of OpenAI tool dicts
    result = bridge.call_tool('mcp__github__list_issues', {'repo': 'org/repo'})
"""

from lib.mcp.client import get_bridge

__all__ = ['get_bridge']
