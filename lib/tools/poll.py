"""Unified async-handle tools: ``poll`` and ``kill`` (pure-Rust backed)."""

from lib.tools import _rust_bridge as _bridge

POLL_WAIT_CAP_S = 1500
AUTO_BACKGROUND_AFTER_S = 120

_CATALOG = _bridge.call('tool_catalog_static', {'module': 'poll_static'})
POLL_TOOL = _CATALOG['poll_tool']
KILL_TOOL = _CATALOG['kill_tool']
del _CATALOG

BACKGROUND_TOOL_NAMES = frozenset({'poll', 'kill'})


def coordinator_poll_tool() -> dict:
    """``poll`` as a bound Coordinator sees it."""
    return dict(_bridge.call('poll_coordinator_tool', {}))


__all__ = [
    'POLL_TOOL', 'KILL_TOOL', 'BACKGROUND_TOOL_NAMES', 'POLL_WAIT_CAP_S',
    'AUTO_BACKGROUND_AFTER_S', 'coordinator_poll_tool',
]
