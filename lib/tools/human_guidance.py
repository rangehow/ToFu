"""lib/tools/human_guidance.py — Structured human-in-the-loop question tool (pure-Rust backed)."""

from lib.tools import _rust_bridge as _bridge

_CATALOG = _bridge.call('tool_catalog_static', {'module': 'human_guidance'})
ASK_HUMAN_TOOL = _CATALOG['ASK_HUMAN_TOOL']
ASK_HUMAN_TOOL_NAME = _CATALOG['ASK_HUMAN_TOOL_NAME']
HUMAN_GUIDANCE_TOOL_NAMES = frozenset(_CATALOG['HUMAN_GUIDANCE_TOOL_NAMES'])
del _CATALOG

__all__ = ['ASK_HUMAN_TOOL', 'ASK_HUMAN_TOOL_NAME', 'HUMAN_GUIDANCE_TOOL_NAMES']
