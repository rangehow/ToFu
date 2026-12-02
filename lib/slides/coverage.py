"""Source coverage: headline results and figures a deck must carry (single-path pure Rust)."""

from __future__ import annotations

from decimal import Decimal

from lib.slides._rust_bridge import call as _rust_call

__all__ = ['figure_index', 'inventory_prompt', 'parse_inventory',
           'assign_coverage', 'shows_entry', 'measured_numbers']


def _references(text: str) -> set[str]:
    return set(_rust_call('slides_coverage_references', {'text': str(text or '')}))


def measured_numbers(text: str) -> set:
    """Percentages and fractional numbers written in ``text``, as Decimals."""
    nums = _rust_call('slides_coverage_measured_numbers', {'text': str(text or '')})
    return {Decimal(s) for s in nums}


def measured_numbers_in(texts) -> set:
    out = set()
    for text in texts:
        out |= measured_numbers(str(text or ''))
    return out


def figure_index(cards: list[dict]) -> dict:
    """``{'Figure 5': {'caption': 'M12', 'units': [...], 'numbers': [...]}}``."""
    return dict(_rust_call(
        'slides_coverage_figure_index', {'cards': list(cards or [])}))


def content_page_capacity(max_pages: int) -> int:
    """Content pages in a deck of ``max_pages``."""
    return int(_rust_call(
        'slides_coverage_content_page_capacity', {'max_pages': int(max_pages)}))


def inventory_prompt(material_listing: str, figures: dict, *, lang: str,
                     capacity: int) -> str:
    """Build the headline-results inventory prompt."""
    return str(_rust_call('slides_coverage_inventory_prompt', {
        'material_listing': str(material_listing or ''),
        'figures': dict(figures or {}),
        'lang': str(lang or 'zh'),
        'capacity': int(capacity),
    }))


def parse_inventory(content: str, cards: list[dict], figures: dict, *,
                    capacity: int) -> list[dict]:
    """Validated headline entries ``H1..Hn``; unknown units and values dropped."""
    return list(_rust_call('slides_coverage_parse_inventory', {
        'content': str(content or ''),
        'cards': list(cards or []),
        'figures': dict(figures or {}),
        'capacity': int(capacity),
    }))


def shows_entry(entry: dict, texts) -> bool:
    """Whether reader-visible ``texts`` show one of an entry's numbers."""
    return bool(_rust_call('slides_coverage_shows_entry', {
        'entry': dict(entry or {}),
        'texts': [str(t or '') for t in texts],
    }))


def assign_coverage(coverage: dict | None, pages: list[dict]
                    ) -> tuple[list[list[dict]], list[str]]:
    """Per page: the entries it carries; and the gaps no page closes."""
    res = _rust_call('slides_coverage_assign', {
        'coverage': coverage,
        'pages': list(pages or []),
    })
    return list(res['assigned']), list(res['errors'])
