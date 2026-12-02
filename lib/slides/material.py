"""Caller-supplied source material as citable evidence units (single-path pure Rust)."""

from __future__ import annotations

from decimal import Decimal
import re

from lib.slides._rust_bridge import call as _rust_call

__all__ = ['material_cards', 'format_material_cards', 'evidence_numbers',
           'NUMBER_RE']

#: Numbers as written in sources: 17,303 · 2.8 · .5 · 95.4% · −20.8 · 1e-3.
NUMBER_RE = re.compile(
    r'(?<![A-Za-z0-9_.,])(?:\d{1,3}(?:,\d{3})+|\d+)(?:\.\d+)?'
    r'|(?<![A-Za-z0-9_])\.\d+')


def material_cards(text: str) -> list[dict]:
    """Split material into verbatim evidence units with nearest headings."""
    return list(_rust_call('slides_material_cards', {'text': str(text or '')}))


def format_material_cards(cards: list[dict]) -> str:
    """Outline-prompt listing: one ``[M#] (§ heading) text`` line per unit."""
    return str(_rust_call(
        'slides_material_format_cards', {'cards': list(cards or [])}))


def evidence_numbers(texts) -> set:
    """Every number written in ``texts`` as an exact Decimal."""
    items = [str(t or '') for t in texts]
    nums = _rust_call('slides_material_evidence_numbers', {'texts': items})
    return {Decimal(s) for s in nums}
