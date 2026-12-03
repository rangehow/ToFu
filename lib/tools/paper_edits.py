"""Academic paper edit-proposal tool definition (pure-Rust backed)."""
from __future__ import annotations

from lib.tools import _rust_bridge as _bridge

_CATALOG = _bridge.call('tool_catalog_static', {'module': 'paper_edits'})
PAPER_PROPOSE_EDITS_TOOL = _CATALOG['PAPER_PROPOSE_EDITS_TOOL']
PAPER_EDITS_TOOL_NAMES = frozenset(_CATALOG['PAPER_EDITS_TOOL_NAMES'])
del _CATALOG
