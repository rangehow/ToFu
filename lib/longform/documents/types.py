"""Document types: what varies between a paper, a resume and a report (Rust-backed)."""
from __future__ import annotations

from dataclasses import dataclass

from lib.research import _rust_bridge as _rb

__all__ = ['DocumentType', 'DOCUMENT_TYPES', 'document_type']


@dataclass(frozen=True)
class DocumentType:
    name: str
    sections: tuple[tuple[str, str], ...]
    reviewer: str
    rubric: tuple[tuple[str, str], ...]
    needs_venue: bool
    evidence_audit: bool
    novelty_positioning: bool
    body_end_after: str = ''


def _from_row(row: dict) -> DocumentType:
    return DocumentType(
        name=row['name'],
        sections=tuple((a, b) for a, b in row['sections']),
        reviewer=row['reviewer'],
        rubric=tuple((a, b) for a, b in row['rubric']),
        needs_venue=bool(row['needs_venue']),
        evidence_audit=bool(row['evidence_audit']),
        novelty_positioning=bool(row['novelty_positioning']),
        body_end_after=str(row.get('body_end_after') or ''),
    )


def _load_types() -> dict[str, DocumentType]:
    raw = _rb.call('longform_document_types_all')
    return {name: _from_row(row) for name, row in raw.items()}


DOCUMENT_TYPES: dict[str, DocumentType] = _load_types()
PAPER = DOCUMENT_TYPES['paper']
RESUME = DOCUMENT_TYPES['resume']
LONGFORM = DOCUMENT_TYPES['longform']


def document_type(name: str) -> DocumentType:
    return _from_row(_rb.call('longform_get_document_type', {'name': str(name)}))
