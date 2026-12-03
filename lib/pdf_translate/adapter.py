"""Block-level translation adapter for the PDF translation pipeline (Rust-backed)."""

from __future__ import annotations

from collections.abc import Callable, Mapping
from typing import Any

from lib.server_boot._tail_bridge import call as _tail_call

from .layout import SourceBand, _call_translate, fit_refusal
from .model import (
    BlockTranslation, GlossaryHit, LayoutBudget, PageTranslation, TranslationInputError,
)

ModelCall = Callable[[str], str]


def _make_bt(item: dict[str, Any], budget: LayoutBudget, status: str,
             translated_text: str = '', hits: tuple[GlossaryHit, ...] = (),
             refusal: Any = None, error: str | None = None) -> BlockTranslation:
    return BlockTranslation(
        block_id=item['block_id'], block_index=item['block_index'], kind=item['kind'],
        status=status, source_text=item['source_text'], translated_text=translated_text,
        budget=budget, glossary_hits=hits, refusal=refusal, error=error,
    )


def translate_page(
    page: Mapping[str, Any],
    *,
    target_language: str,
    model_call: ModelCall,
    glossary: Mapping[str, str] | None = None,
    page_id: str | None = None,
) -> PageTranslation:
    """Translate every text-bearing block of one extracted page."""
    if not isinstance(page, Mapping):
        raise TranslationInputError('page must be a mapping from the extractor')
    if not callable(model_call):
        raise TypeError('model_call must be callable')
    if glossary is not None:
        if not isinstance(glossary, Mapping):
            raise TypeError('glossary must be a mapping of source term to rendering')
        if any(not isinstance(k, str) or not k for k in glossary):
            raise ValueError('glossary keys must be non-empty strings')

    plan = _call_translate('pdf_translate.plan_page_translation', {
        'page': page, 'target_language': target_language,
        'glossary': dict(glossary) if glossary is not None else None, 'page_id': page_id,
    }, sanitize=True)
    blocks, validated_glossary = page['blocks'], plan['validated_glossary']
    results: list[BlockTranslation] = []

    for item in plan['items']:
        budget, band = LayoutBudget(**item['budget']), SourceBand(**item['band'])
        if item['action'] == 'skip':
            results.append(_make_bt(item, budget, 'skipped_no_text'))
            continue
        try:
            response = model_call(item['prompt'])
        except Exception as exc:
            results.append(_make_bt(item, budget, 'failed', error=f'{type(exc).__name__}: {exc}'))
            continue
        is_str = isinstance(response, str)
        fin = _tail_call('pdf_translate.finalize_block_response', {
            'response': response if is_str else None, 'response_is_str': is_str,
            'response_type_name': type(response).__name__, 'glossary': validated_glossary,
        })
        hits = tuple(GlossaryHit(**h) for h in fin['glossary_hits'])
        if not fin['ok']:
            results.append(_make_bt(item, budget, 'failed', fin['translated_text'], hits, error=fin['error']))
            continue
        refusal = fit_refusal(
            block_id=item['block_id'], block_index=item['block_index'], kind=item['kind'],
            block=blocks[item['position']], band=band, translated_text=fin['translated_text'],
        )
        results.append(_make_bt(
            item, budget, 'failed' if refusal is not None else 'translated',
            fin['translated_text'], hits, refusal=refusal,
        ))

    return PageTranslation(
        page_id=plan['page_id'], page_number=plan['page_number'],
        target_language=target_language, blocks=tuple(results),
    )
