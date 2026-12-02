"""Acronym extraction + precision stoplists for the terminology audit — Rust-backed single path."""

from __future__ import annotations

from lib.log import get_logger
from lib.paper._rust_bridge import call as _rust_call

logger = get_logger(__name__)

_CONST_MAP = {
    '_STOPWORDS': 'stopwords',
    '_WELL_KNOWN_ACRONYMS': 'well_known_acronyms',
    '_COMMON_WORDS': 'common_words',
}


def __getattr__(name: str):
    if name in _CONST_MAP:
        raw = _rust_call('terminology_constants', {})
        for py_name, key in _CONST_MAP.items():
            globals()[py_name] = frozenset(raw[key])
        return globals()[name]
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


def _has_two_caps(token: str) -> bool:
    return bool(_rust_call('has_two_caps', {'token': token}))


def _is_common_word(term: str) -> bool:
    """True if ``term`` is an ordinary English / scaffolding word, not a term."""
    return bool(_rust_call('is_common_word', {'term': term}))


def _strip_code(text: str) -> str:
    """Remove fenced + inline code so identifiers inside code are never flagged."""
    return _rust_call('strip_code', {'text': text})


def _extract_acronyms(text: str) -> set[str]:
    """Return the set of candidate specialist acronyms in ``text``."""
    return set(_rust_call('extract_acronyms_ordered', {'text': text}))


def _is_named_entity(term: str) -> bool:
    """True if ``term`` is a MIXED-CASE (CamelCase) proper-noun-style label."""
    return bool(_rust_call('is_named_entity', {'term': term}))
