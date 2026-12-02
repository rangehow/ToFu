"""Deck-level creative contract for coherent, non-repetitive slides (single-path pure Rust)."""

from __future__ import annotations

from lib.slides._rust_bridge import call as _rust_call

__all__ = [
    'LAYOUT_ARCHETYPES', 'NARRATIVE_ROLES', 'VISUAL_MODALITIES',
    'normalise_deck_plan', 'page_packet',
]

LAYOUT_ARCHETYPES = (
    'full-bleed-hero', 'split-editorial', 'metric-focus', 'diagram-flow',
    'comparison-field', 'timeline-ribbon', 'evidence-quote', 'closing-resolve',
)
NARRATIVE_ROLES = (
    'hook', 'argument', 'explanation', 'evidence', 'contrast', 'progression',
    'resolution',
)
VISUAL_MODALITIES = (
    'hero-image', 'annotated-evidence', 'native-chart', 'native-diagram',
    'timeline', 'comparison', 'table', 'quote', 'code', 'formula', 'map',
    'minimal-type',
)


def normalise_deck_plan(outline: dict) -> dict:
    """Fill storyboard fields and adjacent-page context in place."""
    normalised = _rust_call(
        'slides_creative_plan_normalise_deck',
        {'outline': outline},
        sanitize=True,
    )
    outline.clear()
    outline.update(normalised)
    return outline


def page_packet(brief: dict, page_index: int, total: int, *,
                deck_title: str = '') -> str:
    """The deck-level context injected into one otherwise isolated author."""
    return str(_rust_call('slides_creative_plan_page_packet', {
        'brief': brief,
        'page_index': int(page_index),
        'total': int(total),
        'deck_title': str(deck_title or ''),
    }, sanitize=True))
