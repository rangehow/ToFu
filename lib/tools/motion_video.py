"""lib/tools/motion_video.py — Programmatic motion-graphics video tools (pure-Rust backed)."""

from lib.log import get_logger
from lib.tools import _rust_bridge as _bridge

logger = get_logger(__name__)

_CATALOG = _bridge.call('tool_catalog_static', {'module': 'motion_video'})
_GUIDE_HINT = _CATALOG['_GUIDE_HINT']
MOTION_VIDEO_TOOLS = _CATALOG['MOTION_VIDEO_TOOLS']
MOTION_VIDEO_TOOL_NAMES = set(_CATALOG['MOTION_VIDEO_TOOL_NAMES'])
del _CATALOG

__all__ = ['MOTION_VIDEO_TOOLS', 'MOTION_VIDEO_TOOL_NAMES']
