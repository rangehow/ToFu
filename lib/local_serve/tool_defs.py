"""lib/local_serve/tool_defs.py — LLM tool schemas for managed local serving (Rust-backed)."""

from __future__ import annotations

from lib.runtime._rust_bridge import call as _rust_call

_DATA = _rust_call('local_serve.tool_defs')
LOCAL_SERVE_TOOLS: list = _DATA['tools']
(
    LOCAL_SERVE_RECOMMEND_TOOL,
    LOCAL_SERVE_PREPARE_TOOL,
    LOCAL_SERVE_DEPLOY_TOOL,
    LOCAL_SERVE_STATUS_TOOL,
    LOCAL_SERVE_LIST_TOOL,
    LOCAL_SERVE_STOP_TOOL,
    LOCAL_SERVE_REMOVE_TOOL,
) = LOCAL_SERVE_TOOLS
LOCAL_SERVE_TOOL_NAMES = frozenset(_DATA['names'])

__all__ = ['LOCAL_SERVE_TOOLS', 'LOCAL_SERVE_TOOL_NAMES']
