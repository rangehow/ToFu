"""Fixed translation instruction template and deterministic glossary pass (Rust-backed)."""

from __future__ import annotations

from typing import Mapping

from lib.server_boot._tail_bridge import call as _tail_call

from .model import GlossaryHit


def build_translation_prompt(source_text: str, target_language: str) -> str:
    """Return the fixed instruction template with source text as inert data."""
    return str(_tail_call('pdf_translate.build_translation_prompt', {
        'source_text': source_text,
        'target_language': target_language,
    }))


def apply_glossary(
    translated_text: str,
    glossary: Mapping[str, str] | None,
) -> tuple[str, tuple[GlossaryHit, ...]]:
    """Replace source-language terms with their caller-supplied renderings."""
    res = _tail_call('pdf_translate.apply_glossary', {
        'translated_text': translated_text,
        'glossary': dict(glossary) if glossary else None,
    })
    hits = tuple(GlossaryHit(**item) for item in res['hits'])
    return str(res['text']), hits
