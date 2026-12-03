"""lib/tools/image_gen.py — Image generation tool definition (pure-Rust backed)."""

from lib.log import get_logger
from lib.tools import _rust_bridge as _bridge

logger = get_logger(__name__)

_CATALOG = _bridge.call('tool_catalog_static', {'module': 'image_gen'})
IMAGE_GEN_TOOL_NAMES = set(_CATALOG['IMAGE_GEN_TOOL_NAMES'])
GENERATE_IMAGE_TOOL = _CATALOG['GENERATE_IMAGE_TOOL']
del _CATALOG

__all__ = ['GENERATE_IMAGE_TOOL', 'IMAGE_GEN_TOOL_NAMES']
