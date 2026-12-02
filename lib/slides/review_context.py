"""Slide review context from the effective outline and its cited evidence (single-path pure Rust)."""

from __future__ import annotations

from lib.slides._rust_bridge import call as _rust_call


def build_review_context(outline: dict, *, page_index: int | None = None,
                         request: str = '', number_sources=None,
                         page_texts=None) -> str:
    """Project bounded evidence and narrative; a plan is not corroboration."""
    return str(_rust_call('slides_review_context_build', {
        'outline': outline or {},
        'page_index': page_index,
        'request': str(request or ''),
        'number_sources': (
            list(number_sources) if number_sources is not None else None
        ),
        'page_texts': (
            [str(t or '') for t in page_texts]
            if page_texts is not None else None
        ),
    }, sanitize=True))
