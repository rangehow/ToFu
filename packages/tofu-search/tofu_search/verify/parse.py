"""Lightweight, self-contained citation parsers routed to Rust ``citations.rs``."""

from __future__ import annotations

from dataclasses import asdict, dataclass, field
import functools
from importlib import import_module

from tofu_search._rust_bridge import bridge as _rb

_native = import_module('tofu_search._native_kernels').native

__all__ = ['Citation', 'parse_bibtex', 'parse_references', 'extract_identifiers',
           'extract_citations_from_text']


@dataclass
class Citation:
    """A structured citation to be verified."""

    key: str = ''
    title: str = ''
    authors: list = field(default_factory=list)
    year: str = ''
    doi: str = ''
    arxiv_id: str = ''
    entry_type: str = ''
    raw: str = ''

    def to_dict(self) -> dict:
        return asdict(self)


def _from_row(row: dict) -> Citation:
    return Citation(
        key=row.get('key', ''),
        title=row.get('title', ''),
        authors=list(row.get('authors') or []),
        year=row.get('year', ''),
        doi=row.get('doi', ''),
        arxiv_id=row.get('arxiv_id', ''),
        entry_type=row.get('entry_type', ''),
        raw=row.get('raw', ''),
    )


def extract_identifiers(raw: str) -> tuple[str, str]:
    """Return ``(doi, arxiv_id)`` found anywhere in *raw* (either may be '')."""
    if not raw:
        return ('', '')
    res = _rb.call('citations', {'action': 'extract_identifiers', 'text': str(raw)})
    return (res.get('doi', ''), res.get('arxiv_id', ''))


def parse_bibtex(text: str) -> list[Citation]:
    """Parse a BibTeX string into a list of :class:`Citation`."""
    if not text:
        return []
    rows = _rb.call('citations', {'action': 'parse_bibtex', 'text': str(text)})
    return [_from_row(r) for r in rows]


def parse_references(text: str) -> list[Citation]:
    """Best-effort parse of a freeform reference list."""
    if not text:
        return []
    rows = _rb.call('citations', {'action': 'parse_references', 'text': str(text)})
    return [_from_row(r) for r in rows]


def extract_citations_from_text(text: str) -> list[Citation]:
    """Harvest EVERY distinct DOI / arXiv identifier mentioned in *text*."""
    if not text:
        return []
    rows = _rb.call('citations', {'action': 'extract_citations', 'text': str(text)})
    return [_from_row(r) for r in rows]


PYTHON_KERNELS = {
    'extract_identifiers': extract_identifiers,
    'parse_bibtex': parse_bibtex,
    'parse_references': parse_references,
    'extract_citations_from_text': extract_citations_from_text,
}
if _native is not None:
    def _native_or_oracle(name, native_parse):
        oracle = PYTHON_KERNELS[name]

        @functools.wraps(oracle)
        def parse(text):
            if type(text) is str:
                try:
                    return [Citation(*row) for row in native_parse(text)]
                except UnicodeEncodeError:
                    pass
            return oracle(text)
        return parse

    parse_bibtex = _native_or_oracle('parse_bibtex', _native.parse_bibtex)
    parse_references = _native_or_oracle('parse_references', _native.parse_references)
    extract_citations_from_text = _native_or_oracle('extract_citations_from_text',
                                                    _native.extract_citations_from_text)

    @functools.wraps(extract_identifiers)
    def extract_identifiers(raw: str) -> tuple[str, str]:
        if type(raw) is str:
            try:
                return _native.extract_identifiers(raw)
            except UnicodeEncodeError:
                pass
        return PYTHON_KERNELS['extract_identifiers'](raw)
