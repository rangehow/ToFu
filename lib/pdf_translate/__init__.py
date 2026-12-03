"""Block-level translation for the PDF translation pipeline (Rust-backed)."""

from .adapter import ModelCall, translate_page
from .layout import (
    NON_TEXT_KINDS, TEXT_BEARING_KINDS, SourceBand, fit_refusal,
    font_spec_for_block, is_text_bearing, layout_budget_with_band, source_band,
)
from .model import (
    BlockTranslation, GlossaryHit, LayoutBudget, PageTranslation,
    TranslationInputError, TranslationStatus,
)
from .prompt import apply_glossary, build_translation_prompt

__all__ = [
    'BlockTranslation', 'GlossaryHit', 'LayoutBudget', 'ModelCall',
    'NON_TEXT_KINDS', 'PageTranslation', 'SourceBand', 'TEXT_BEARING_KINDS',
    'TranslationInputError', 'TranslationStatus', 'apply_glossary',
    'build_translation_prompt', 'fit_refusal', 'font_spec_for_block',
    'is_text_bearing', 'layout_budget_with_band', 'source_band', 'translate_page',
]
