"""Result model for block-level translation of extracted PDF pages."""

from __future__ import annotations

from dataclasses import dataclass
from typing import Literal, Mapping

from ..pdf_relayout import LayoutRefusal

TranslationStatus = Literal['translated', 'skipped_no_text', 'failed']


class TranslationInputError(ValueError):
    """The extracted page model is missing required geometry or is inconsistent."""


@dataclass(frozen=True, slots=True)
class LayoutBudget:
    available_width_pt: float
    available_height_pt: float
    limiting_element: str


@dataclass(frozen=True, slots=True)
class GlossaryHit:
    source_term: str
    target_term: str
    occurrences: int


@dataclass(frozen=True, slots=True)
class BlockTranslation:
    block_id: str
    block_index: int
    kind: str
    status: TranslationStatus
    source_text: str
    translated_text: str
    budget: LayoutBudget | None
    glossary_hits: tuple[GlossaryHit, ...] = ()
    refusal: LayoutRefusal | None = None
    error: str | None = None

    @property
    def is_translated(self) -> bool: return self.status == 'translated'


@dataclass(frozen=True, slots=True)
class PageTranslation:
    page_id: str
    page_number: int
    target_language: str
    blocks: tuple[BlockTranslation, ...]

    def block(self, block_id: str) -> BlockTranslation | None:
        return next((item for item in self.blocks if item.block_id == block_id), None)

    @property
    def translations(self) -> Mapping[str, str]:
        return {b.block_id: b.translated_text for b in self.blocks if b.status == 'translated'}

    @property
    def failures(self) -> tuple[BlockTranslation, ...]:
        return tuple(b for b in self.blocks if b.status == 'failed')

    @property
    def refusals(self) -> tuple[LayoutRefusal, ...]:
        return tuple(b.refusal for b in self.blocks if b.refusal is not None)

    @property
    def accepted(self) -> bool: return not self.failures
