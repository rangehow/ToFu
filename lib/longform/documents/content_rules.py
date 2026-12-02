"""Source-level checks for the pinned IJCAI/AAAI 2027 content policies (Rust-backed)."""
from __future__ import annotations

from lib.research import _rust_bridge as _rb

__all__ = ['content_rule_rows']


def content_rule_rows(ed: dict, source: str, *, stage: str = 'submission',
                      track: str = '', pages: int | None = None,
                      page_limit: int | None = None,
                      nonreference_end_page: int | None = None) -> list[dict]:
    """Check expanded TeX against exact pinned content rules."""
    return _rb.call(
        'longform_content_rule_rows',
        {
            'ed': ed,
            'source': source or '',
            'stage': stage,
            'track': track,
            'pages': pages,
            'page_limit': page_limit,
            'nonreference_end_page': nonreference_end_page,
        },
        sanitize=True,
    )
