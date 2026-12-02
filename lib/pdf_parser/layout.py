"""Bridge from extracted PDF structure to the re-layout input model (pure-Rust engine)."""

from __future__ import annotations

from dataclasses import dataclass

from lib.billing import _rust_bridge
from lib.pdf_relayout import (
    Block,
    Column,
    FontSpec,
    LayoutInputError,
    PageLayout,
    Rect,
)


@dataclass(frozen=True, slots=True)
class PreservedBlock:
    """One source block the layout model does not own."""

    block_id: str
    kind: str
    bbox: Rect
    reason: str


@dataclass(frozen=True, slots=True)
class AdaptedPage:
    """A page layout plus the extraction blocks deliberately left in place."""

    layout: PageLayout
    preserved: tuple[PreservedBlock, ...]

    def translated_block_ids(self) -> tuple[str, ...]:
        return tuple(
            block.block_id for block in self.layout.blocks if not block.is_fixed
        )


def _hydrate_adapted(data: dict) -> AdaptedPage:
    page_rect = Rect(*data['page'])
    columns = tuple(Column(int(c['column_id']), Rect(*c['bbox'])) for c in data['columns'])
    blocks = tuple(
        Block(
            block_id=b['block_id'],
            kind=b['kind'],
            bbox=Rect(*b['bbox']),
            column=int(b['column']),
            font=(
                FontSpec(
                    b['font']['family'],
                    float(b['font']['size_pt']),
                    float(b['font']['leading_pt']),
                    b['font']['weight'],
                )
                if b['font'] is not None
                else None
            ),
            attached_to=b['attached_to'],
            source_text=b['source_text'],
        )
        for b in data['blocks']
    )
    preserved = tuple(
        PreservedBlock(p['block_id'], p['kind'], Rect(*p['bbox']), p['reason'])
        for p in data['preserved']
    )
    layout = PageLayout(
        page_id=data['page_id'],
        page=page_rect,
        columns=columns,
        blocks=blocks,
    )
    return AdaptedPage(layout=layout, preserved=preserved)


def page_layout_from_structure(page: dict) -> AdaptedPage:
    """Map one ``extract_pdf_structure`` page to a solver input."""
    data = _rust_bridge.call('pdf_page_layout_from_structure', {'page': page}, sanitize=True)
    return _hydrate_adapted(data)


def page_layouts_from_structure(structure: dict) -> tuple[AdaptedPage, ...]:
    """Map every supported page of an extracted document."""
    pages = _rust_bridge.call('pdf_page_layouts_from_structure', {'structure': structure}, sanitize=True)
    return tuple(_hydrate_adapted(item) for item in pages)


__all__ = [
    'AdaptedPage',
    'LayoutInputError',
    'PreservedBlock',
    'page_layout_from_structure',
    'page_layouts_from_structure',
]
