"""Academic LaTeX paper build, layout, and arXiv import tool definitions (pure-Rust backed)."""
from __future__ import annotations

from lib.tools import _rust_bridge as _bridge

_CATALOG = _bridge.call('tool_catalog_static', {'module': 'paper_build'})
PAPER_BUILD_TOOL = _CATALOG['PAPER_BUILD_TOOL']
PAPER_LAYOUT_TOOL = _CATALOG['PAPER_LAYOUT_TOOL']
PAPER_ARXIV_IMPORT_TOOL = _CATALOG['PAPER_ARXIV_IMPORT_TOOL']
PAPER_BUILD_TOOL_NAMES = frozenset(_CATALOG['PAPER_BUILD_TOOL_NAMES'])
del _CATALOG
