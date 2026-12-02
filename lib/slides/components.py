"""Semantic PPTD components expanded into editable native primitives (single-path pure Rust)."""

from __future__ import annotations

from lib.slides._rust_bridge import call as _rust_call

__all__ = ['COMPONENT_TYPES', 'expand_page_components']

COMPONENT_TYPES = (
    'metric', 'quote', 'comparison', 'timeline', 'process', 'code',
)


def expand_page_components(page: dict) -> list[dict]:
    """Return primitive elements plus expanded semantic page components."""
    return list(_rust_call(
        'slides_components_expand', {'page': page}, sanitize=True))
