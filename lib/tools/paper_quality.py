"""Academic paper quality-gate, review, and scaffolding tool definitions (pure-Rust backed)."""
from __future__ import annotations

from lib.tools import _rust_bridge as _bridge

_CATALOG = _bridge.call('tool_catalog_static', {'module': 'paper_quality'})
PAPER_CHECK_TOOL = _CATALOG['PAPER_CHECK_TOOL']
PAPER_REVIEW_TOOL = _CATALOG['PAPER_REVIEW_TOOL']
PAPER_SCAFFOLD_TOOL = _CATALOG['PAPER_SCAFFOLD_TOOL']
PAPER_QUALITY_TOOL_NAMES = frozenset(_CATALOG['PAPER_QUALITY_TOOL_NAMES'])
del _CATALOG
