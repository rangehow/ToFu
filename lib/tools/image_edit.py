"""lib/tools/image_edit.py — Image inspection tool definition (pure-Rust backed)."""

from lib.log import get_logger
from lib.tools import _rust_bridge as _bridge

logger = get_logger(__name__)

_CATALOG = _bridge.call('tool_catalog_static', {'module': 'image_edit'})
IMAGE_EDIT_TOOL_NAMES = set(_CATALOG['IMAGE_EDIT_TOOL_NAMES'])
INSPECT_IMAGE_TOOL = _CATALOG['INSPECT_IMAGE_TOOL']
del _CATALOG

__all__ = ['INSPECT_IMAGE_TOOL', 'IMAGE_EDIT_TOOL_NAMES']
