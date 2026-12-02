"""Source-geometry budgets and solver-backed fit checks for block translation (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass, replace
from typing import Any, Mapping, Sequence

from lib.server_boot._tail_bridge import call as _tail_call

from ..pdf_relayout import Block, Column, FontSpec, LayoutRefusal, PageLayout, Rect, solve_page
from .model import LayoutBudget, TranslationInputError

TEXT_BEARING_KINDS = frozenset({
    'title', 'heading', 'paragraph', 'text', 'list', 'caption', 'formula', 'header', 'footer',
})
NON_TEXT_KINDS = frozenset({'figure', 'table', 'rule', 'separator'})


def _call_translate(op: str, payload: dict[str, Any], *, sanitize: bool = False) -> Any:
    try:
        return _tail_call(op, payload, sanitize=sanitize, strict=not sanitize)
    except RuntimeError as exc:
        if getattr(exc, 'error_type', '') == 'TranslationInputError':
            raise TranslationInputError(str(exc)) from None
        raise


@dataclass(frozen=True, slots=True)
class SourceBand:
    left_pt: float
    right_pt: float
    top_pt: float
    bottom_pt: float
    limiting_element: str

    @property
    def width_pt(self) -> float: return self.right_pt - self.left_pt

    @property
    def height_pt(self) -> float: return self.bottom_pt - self.top_pt


def is_text_bearing(kind: str) -> bool:
    return bool(_tail_call('pdf_translate.is_text_bearing', {'kind': str(kind or '')}))


def solver_kind_for(kind: str) -> str:
    return str(_call_translate('pdf_translate.solver_kind_for', {'kind': kind}))


def font_spec_for_block(block: Mapping[str, Any]) -> FontSpec:
    return FontSpec(**_call_translate('pdf_translate.font_spec_for_block', {'block': block}, sanitize=True))


def layout_budget_with_band(
    *,
    page_width: float,
    page_height: float,
    page_columns: Sequence[Mapping[str, Any]],
    page_blocks: Sequence[Mapping[str, Any]],
    block: Mapping[str, Any],
) -> tuple[LayoutBudget, SourceBand]:
    block_pos = next((i for i, o in enumerate(page_blocks) if o is block), -1)
    res = _call_translate('pdf_translate.source_band', {
        'page_width': float(page_width), 'page_height': float(page_height),
        'page_columns': list(page_columns), 'page_blocks': list(page_blocks),
        'block': block, 'block_pos': block_pos,
    }, sanitize=True)
    return LayoutBudget(**res['budget']), SourceBand(**res['band'])


def source_band(
    *,
    page_width: float,
    page_height: float,
    page_columns: Sequence[Mapping[str, Any]],
    page_blocks: Sequence[Mapping[str, Any]],
    block: Mapping[str, Any],
) -> SourceBand:
    return layout_budget_with_band(
        page_width=page_width, page_height=page_height,
        page_columns=page_columns, page_blocks=page_blocks, block=block,
    )[1]


def fit_refusal(
    *,
    block_id: str,
    block_index: int,
    kind: str,
    block: Mapping[str, Any],
    band: SourceBand,
    translated_text: str,
) -> LayoutRefusal | None:
    prep = _call_translate('pdf_translate.prepare_fit_check', {
        'block_id': block_id, 'block_index': block_index, 'kind': kind, 'block': block,
        'band': {
            'left_pt': band.left_pt, 'right_pt': band.right_pt,
            'top_pt': band.top_pt, 'bottom_pt': band.bottom_pt,
            'limiting_element': band.limiting_element,
        },
    }, sanitize=True)
    if prep['immediate_refusal'] is not None:
        return LayoutRefusal(**prep['immediate_refusal'])
    spec = prep['layout_spec']
    layout = PageLayout(
        page_id=spec['page_id'], page=Rect(*spec['page']),
        columns=(Column(0, Rect(*spec['column'])),),
        blocks=(Block(block_id=block_id, kind=spec['solver_kind'],
                      bbox=Rect(*spec['source_rect']), column=0,
                      font=FontSpec(**spec['font'])),),
    )
    plan = solve_page(layout, {block_id: translated_text})
    if not plan.refusals:
        return None
    refusal = plan.refusals[0]
    rewritten = _tail_call('pdf_translate.rewrite_fit_refusal', {
        'refusal': {'message': refusal.message, 'limiting_element': refusal.limiting_element},
        'limiting_element': band.limiting_element,
    })
    return replace(refusal, message=rewritten['message'], limiting_element=rewritten['limiting_element'])
