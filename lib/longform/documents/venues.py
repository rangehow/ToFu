"""Venue kits: per-year template registry entry points and fresh-paper frames (Rust-backed)."""
from __future__ import annotations

from lib.research import _rust_bridge as _rb
from . import venue_registry as registry

__all__ = ['FRAMES', 'STAGES', 'venue_terms', 'fetch_official_kit', 'frame_main_tex']

STAGES = registry.STAGES


def venue_terms(venue_name: str, *, year=None, paper_type: str | None = None,
                track: str | None = None, stage: str = 'submission',
                draft_on: str | None = None) -> dict:
    """The pinned edition's terms for one paper; ``registry.TemplateRefused`` on refusal."""
    cat = registry.load_catalogue()
    return _rb.call(
        'longform_venue_terms',
        {
            'venue_name': venue_name,
            'year': year,
            'paper_type': paper_type,
            'track': track,
            'stage': stage,
            'draft_on': draft_on,
            'catalogue': cat,
        },
        sanitize=True,
    )


def fetch_official_kit(edition_id: str, destination, *, download=registry.http_download) -> dict:
    """Fetch and verify one pinned edition's official kit; return provenance."""
    ed = registry.edition(edition_id)
    if ed['status'] not in ('pinned',):
        raise registry.TemplateRefused(f'{ed["conference"]} is {ed["status"]}; it has no '
                                       'buildable pinned template')
    return registry.fetch_pinned_kit(ed, destination, download=download)


def frame_main_tex(family: str, kit: dict, *, title: str, authors: str,
                   abstract: str, body: str, bibfile: str) -> str:
    """A fresh paper's ``main.tex`` in the kit family's official frame."""
    return str(_rb.call(
        'longform_frame_main_tex',
        {
            'family': family,
            'kit': kit,
            'title': title,
            'authors': authors,
            'abstract': abstract,
            'body': body,
            'bibfile': bibfile,
        },
        sanitize=True,
    ))


def _make_frame(family: str):
    return lambda kit, title, authors, abstract, body, bibfile: frame_main_tex(
        family, kit, title=title, authors=authors, abstract=abstract, body=body, bibfile=bibfile
    )


FRAMES = {
    family: _make_frame(family)
    for family in ('acl', 'iclr', 'colm', 'neurips', 'icml', 'aaai', 'cvpr')
}
