"""Glossary-table parsing for the terminology audit — Rust-backed single path."""

from __future__ import annotations

from lib.log import get_logger
from lib.paper._rust_bridge import call as _rust_call

logger = get_logger(__name__)


def _parse_glossary(glossary_body: str) -> dict[str, str]:
    """Parse the glossary table → ``{term: definition}``."""
    rows = _rust_call('parse_glossary', {'glossary_body': glossary_body})
    return {term: definition for term, definition in rows}
