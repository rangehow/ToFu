"""Deterministic peer-review dossier + paper skeleton scaffolds (Rust-backed)."""
from __future__ import annotations

from lib.paper._rust_bridge import call as _rust_call
from lib.paper.checks import read_tex_sources

_SOURCE_BUDGET_BYTES = 8 * 1024 * 1024


def build_review_dossier(root, main_file: str, *,
                         max_chars: int = 24000) -> str:
    """Assemble the review packet for the calling model. Deterministic."""
    sources, bibs = read_tex_sources(root, budget_bytes=_SOURCE_BUDGET_BYTES)
    return _rust_call('build_review_dossier_from_sources', {
        'tex_sources': [[s.path, s.text] for s in sources],
        'bib_sources': [[b.path, b.raw] for b in bibs],
        'main_file': str(main_file or ''),
        'max_chars': int(max_chars),
    })


def build_scaffold(title: str, sections: list[str], *,
                   bibliography: str = 'refs') -> dict:
    """Render a paper skeleton as pure text (no writes)."""
    return _rust_call('build_scaffold', {
        'title': str(title or ''),
        'sections': [str(s or '') for s in (sections or [])],
        'bibliography': str(bibliography or 'refs'),
    })
