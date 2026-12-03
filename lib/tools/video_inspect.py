"""lib/tools/video_inspect.py — Video inspection tool definition (pure-Rust backed)."""

from lib.tools import _rust_bridge as _bridge

_CATALOG = _bridge.call('tool_catalog_static', {'module': 'video_inspect'})
VIDEO_INSPECT_TOOL_NAMES = frozenset(_CATALOG['VIDEO_INSPECT_TOOL_NAMES'])
INSPECT_VIDEO_TOOL = _CATALOG['INSPECT_VIDEO_TOOL']
del _CATALOG

__all__ = ['INSPECT_VIDEO_TOOL', 'VIDEO_INSPECT_TOOL_NAMES']
