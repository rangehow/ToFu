"""Citation search, insertion, and audit tool definitions (pure-Rust backed)."""
from __future__ import annotations

from lib.tools import _rust_bridge as _bridge

_CATALOG = _bridge.call('tool_catalog_static', {'module': 'paper_citations'})
PAPER_CITE_SEARCH_TOOL = _CATALOG['PAPER_CITE_SEARCH_TOOL']
PAPER_CITE_INSERT_TOOL = _CATALOG['PAPER_CITE_INSERT_TOOL']
PAPER_CITATION_AUDIT_TOOL = _CATALOG['PAPER_CITATION_AUDIT_TOOL']
PAPER_CITATION_TOOL_NAMES = frozenset(_CATALOG['PAPER_CITATION_TOOL_NAMES'])
del _CATALOG
