"""Length-aware, pure-CPU placement of translated PDF text blocks (Rust-backed)."""

from __future__ import annotations

from typing import Any, Iterable, Mapping

from lib.server_boot._tail_bridge import call as _tail_call

from .fonts import FontLibrary
from .model import (
    BlockPlacement, LayoutInputError, LayoutInvariantError, LayoutRefusal,
    PageLayout, PagePlan, PlacedLine, Rect, TextRun,
)


def _call_relayout(op: str, payload: dict[str, Any]) -> Any:
    try:
        return _tail_call(op, payload)
    except RuntimeError as exc:
        et = getattr(exc, 'error_type', '')
        if et == 'LayoutInputError':
            raise LayoutInputError(str(exc)) from None
        if et == 'LayoutInvariantError':
            raise LayoutInvariantError(str(exc)) from None
        raise


def _rect(r: Rect) -> list[float]:
    return [r.x0, r.y0, r.x1, r.y1]


def _serialize_layout(layout: PageLayout) -> dict[str, Any]:
    return {
        'page_id': layout.page_id,
        'page': _rect(layout.page),
        'columns': [{'column_id': c.column_id, 'bbox': _rect(c.bbox)} for c in layout.columns],
        'blocks': [
            {
                'block_id': b.block_id, 'kind': b.kind, 'bbox': _rect(b.bbox), 'column': b.column,
                'attached_to': b.attached_to,
                'font': None if b.font is None else {
                    'family': b.font.family, 'size_pt': b.font.size_pt,
                    'leading_pt': b.font.leading_pt, 'weight': b.font.weight,
                },
            }
            for b in layout.blocks
        ],
    }


def _deserialize_placement(raw: dict[str, Any]) -> BlockPlacement:
    lines = tuple(
        PlacedLine(
            text=ln['text'], bbox=Rect(*ln['bbox']), baseline_y=ln['baseline_y'],
            runs=tuple(TextRun(**r) for r in ln['runs']),
        )
        for ln in raw['lines']
    )
    sb = raw.get('source_bbox')
    return BlockPlacement(
        block_id=raw['block_id'], kind=raw['kind'], column=raw['column'],
        bbox=Rect(*raw['bbox']), font_size_pt=raw['font_size_pt'],
        leading_pt=raw['leading_pt'], lines=lines, scale=raw['scale'],
        preserved_geometry=raw['preserved_geometry'],
        attached_to=raw.get('attached_to'),
        source_bbox=Rect(*sb) if sb is not None else None,
    )


def solve_page(
    layout: PageLayout,
    translations: Mapping[str, str],
    *,
    font_dirs: Iterable[str] | None = None,
) -> PagePlan:
    """Return the placement plan for one page."""
    layout_wire, trans_wire = _serialize_layout(layout), dict(translations)
    prep = _call_relayout('pdf_relayout.prepare_solve', {
        'layout': layout_wire, 'translations': trans_wire,
    })
    fonts = FontLibrary(font_dirs)
    glyph_metrics: dict[str, dict[str, dict[str, Any]]] = {}
    for bucket in prep['needed']:
        style, weight = bucket['style'], bucket['weight']
        cmap: dict[str, dict[str, Any]] = {}
        for ch in bucket['chars']:
            face = fonts.face_for_char(ch, style, weight)
            adv_w, upem = face.advance_raw(ch)
            cmap[ch] = {
                'family': face.family, 'path': face.path,
                'ascent_ratio': face.ascent_ratio,
                'advance_width': adv_w, 'units_per_em': upem,
            }
        glyph_metrics[f'{style}|{weight}'] = cmap

    solved = _call_relayout('pdf_relayout.solve_page', {
        'layout': layout_wire, 'translations': trans_wire,
        'glyph_metrics': glyph_metrics, 'missing_glyphs': sorted(fonts.missing_glyphs),
    })
    placements = tuple(_deserialize_placement(item) for item in solved['placements'])
    refusals = tuple(LayoutRefusal(**item) for item in solved['refusals'])
    return PagePlan(
        page_id=layout.page_id, page=layout.page, columns=layout.columns,
        placements=placements, refusals=refusals,
        missing_glyphs=tuple(solved['missing_glyphs']),
        _index={p.block_id: p for p in placements},
    )
