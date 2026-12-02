"""lib/slides/import_pptx.py — PPTX → PPTD import (single-path pure Rust)."""

from __future__ import annotations

import os

from lib.slides._rust_bridge import call as _rust_call

__all__ = ['import_pptx', 'ImportReport']

_EMU_PER_PT = 12700


class ImportReport(dict):
    """{'deck_dir', 'manifest', 'pages', 'theme', 'skipped': [...]}."""


def _pt(v) -> float:
    return round(float(v) / _EMU_PER_PT, 2)


def import_pptx(pptx_path: str, out_dir: str, *, title: str = '',
                slide_numbers=None) -> dict:
    """Convert a PPTX into a PPTD project directory. Returns ImportReport."""
    import yaml

    res = _rust_call('slides_import_pptx', {
        'pptx_path': str(pptx_path),
        'out_dir': str(out_dir),
        'title': str(title or ''),
        'slide_numbers': (
            [int(n) for n in slide_numbers] if slide_numbers is not None else None
        ),
    }, sanitize=True)
    os.makedirs(os.path.join(out_dir, 'pages'), exist_ok=True)
    pages = res.get('pages') or []
    for entry in pages:
        with open(os.path.join(out_dir, entry['name']), 'w', encoding='utf-8') as f:
            yaml.safe_dump(entry['data'], f, allow_unicode=True, sort_keys=False)
    manifest = res['manifest']
    manifest_path = os.path.join(out_dir, 'deck.pptd')
    with open(manifest_path, 'w', encoding='utf-8') as f:
        yaml.safe_dump(manifest, f, allow_unicode=True, sort_keys=False)
    return ImportReport(
        deck_dir=out_dir,
        manifest=manifest_path,
        pages=len(pages),
        theme=manifest['theme'],
        skipped=res.get('skipped') or [],
    )
