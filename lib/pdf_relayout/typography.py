"""Typographic limits and curated font fallback order for PDF re-layout."""

from __future__ import annotations

from lib.server_boot._tail_bridge import call as _tail_call

MIN_READABLE_FONT_SIZE_PT = 7.0
MIN_LEADING_RATIO = 1.08
BLOCK_GAP_PT = 4.0
CAPTION_MIN_GAP_PT = 2.0

FONT_FALLBACK_ORDER: dict[str, tuple[str, ...]] = {
    'sans': ('DejaVu Sans', 'Lato', 'Noto Sans SC'),
    'serif': ('DejaVu Serif', 'Lato', 'Noto Sans SC'),
    'mono': ('DejaVu Sans Mono', 'Noto Sans SC'),
    'cjk': ('Noto Sans SC', 'DejaVu Sans'),
}

FONT_DIRECTORIES: tuple[str, ...] = (
    '/usr/share/fonts',
    '/usr/local/share/fonts',
    '~/.fonts',
    '~/.local/share/fonts',
)

FIXED_BLOCK_KINDS = frozenset({'figure', 'table'})
FLOWABLE_BLOCK_KINDS = frozenset({'text', 'heading', 'caption', 'list', 'formula'})
TEXT_BEARING_KINDS = FLOWABLE_BLOCK_KINDS


def style_for_family(family: str) -> str:
    """Map a source font family name to a curated style stack key."""
    return str(_tail_call('pdf_relayout.style_for_family', {'family': family or ''}))


def weight_for_font_weight(weight: str) -> str:
    """Collapse a source weight descriptor onto the two installed weights."""
    return str(_tail_call('pdf_relayout.weight_for_font_weight', {'weight': weight or ''}))
