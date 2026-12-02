"""Shared, format-neutral table normalization for document extraction (Rust-backed)."""

from __future__ import annotations

from datetime import date, datetime, time
import math
from typing import Iterable, Sequence

from lib.server_boot._tail_bridge import call as _tail_call


def _prep_cell(value: object) -> object:
    if value is None or isinstance(value, (bool, str, int)):
        return value
    if isinstance(value, float):
        return value if math.isfinite(value) else str(value)
    if isinstance(value, datetime):
        return value.isoformat(sep=' ', timespec='seconds')
    if isinstance(value, (date, time)):
        return value.isoformat()
    return str(value)


def _prep_rows(rows: Iterable[Sequence[object]]) -> list[list[object]]:
    return [[_prep_cell(value) for value in row] for row in rows]


def cell_text(value: object) -> str:
    """Return one stable, Markdown-safe cell value."""
    return str(_tail_call('doc_parser.cell_text', {'value': _prep_cell(value)}))


def infer_header_row(rows: Sequence[Sequence[object]]) -> int:
    """Infer a likely header among the first rows of a ragged table."""
    return int(_tail_call('doc_parser.infer_header_row', {'rows': _prep_rows(rows)}))


def render_markdown_table(
    rows: Iterable[Sequence[object]],
    *,
    context_label: str = 'Table context',
) -> str:
    """Render ragged rows with an inferred, repeatable Markdown header."""
    return str(_tail_call('doc_parser.render_markdown_table', {
        'rows': _prep_rows(rows),
        'context_label': context_label,
    }))


__all__ = ['cell_text', 'infer_header_row', 'render_markdown_table']
