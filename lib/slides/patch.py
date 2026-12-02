"""lib/slides/patch.py — deterministic, zero-LLM page edits (single-path pure Rust)."""

from __future__ import annotations

import os

from lib.log import get_logger
from lib.slides._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ['PATCH_OPS', 'apply_page_patch']

PATCH_OPS = frozenset((
    'set_text', 'set_style', 'set_bounds', 'swap_image', 'delete',
    'duplicate'))

_MAX_OPS = 16


def _dump_yaml(data: dict) -> str:
    import yaml
    return yaml.safe_dump(data, allow_unicode=True, sort_keys=False,
                          default_flow_style=False, width=120)


def _load_page_yaml(path: str) -> dict:
    import yaml
    with open(path, encoding='utf-8') as f:
        data = yaml.safe_load(f)
    if not isinstance(data, dict):
        raise ValueError('page file is not a YAML mapping')
    return data


def _apply_ops(deck, raw: dict, ops: list) -> tuple:
    """Mutate ``raw`` in place via pure-Rust patch engine. Returns (changes, errors)."""
    res = _rust_call('slides_patch_apply_ops', {
        'deck_root': str(getattr(deck, 'root', '') or ''),
        'raw': raw,
        'ops': ops,
    }, sanitize=True)
    raw.clear()
    raw.update(res['raw'])
    return list(res['changes']), list(res['errors'])


def _page_layout_findings(deck, page_index: int):
    """Measured glyph-level finding count for ONE page (None = unmeasured)."""
    try:
        from lib.slides.layout_qa import inspect_deck_layout
        result = inspect_deck_layout(deck)
        if not result.get('ran'):
            return None
        pages = result.get('pages') or []
        if 0 <= page_index < len(pages):
            return len(pages[page_index].get('findings') or [])
        return None
    except Exception as e:
        logger.info('[Slides:patch] layout measurement unavailable: %s', e)
        return None


def apply_page_patch(deck_dir: str, page_index: int, ops: list) -> dict:
    """Apply deterministic ops to one page; returns a structured result."""
    from lib.slides.pptd import parse_deck

    if not isinstance(ops, list) or not ops:
        return {'ok': False, 'errors': ['ops must be a non-empty array']}
    if len(ops) > _MAX_OPS:
        return {'ok': False,
                'errors': [f'ops exceeds the {_MAX_OPS}-op patch bound']}
    try:
        deck = parse_deck(os.path.join(deck_dir, 'deck.pptd'))
    except Exception as e:
        logger.debug('apply page patch failed: %s', e)
        return {'ok': False, 'errors': [f'deck unreadable: {e}']}
    if page_index < 0 or page_index >= len(deck.pages):
        return {'ok': False,
                'errors': [f'page {page_index + 1} out of range '
                           f'(deck has {len(deck.pages)} pages)']}
    page = deck.pages[page_index]
    page_abs = os.path.join(deck_dir, page.path)
    try:
        with open(page_abs, encoding='utf-8') as f:
            original_text = f.read()
    except OSError as e:
        return {'ok': False, 'errors': [f'cannot read page file: {e}']}
    try:
        raw = _load_page_yaml(page_abs)
    except Exception as e:
        logger.debug('apply page patch failed: %s', e)
        return {'ok': False, 'errors': [f'page YAML unparseable: {e}']}

    changes, errors = _apply_ops(deck, raw, ops)
    if errors:
        return {'ok': False, 'errors': errors, 'changes': changes}

    from lib.slides.author import _validate_page_text
    patched_text = _dump_yaml(raw)
    findings = _validate_page_text(deck, page.path, patched_text)
    if findings:
        return {'ok': False,
                'errors': [f'validation: {f}' for f in findings[:8]],
                'changes': changes}

    baseline = _page_layout_findings(deck, page_index)

    from lib.json_store import write_text_atomic
    write_text_atomic(page_abs, patched_text)
    try:
        deck = parse_deck(os.path.join(deck_dir, 'deck.pptd'))
    except Exception as e:
        write_text_atomic(page_abs, original_text)
        return {'ok': False, 'errors': [f're-parse failed (restored): {e}'],
                'changes': changes}

    measured = _page_layout_findings(deck, page_index)
    layout_checked = measured is not None and baseline is not None
    if layout_checked and measured > baseline:
        write_text_atomic(page_abs, original_text)
        return {'ok': False,
                'errors': [f'layout regression: measured findings rose '
                           f'{baseline} → {measured}; page restored'],
                'changes': changes, 'layout_checked': True}

    preview = os.path.join(deck_dir, 'preview', 'pages',
                           f'{page_index + 1:02d}.png')
    try:
        from lib.slides.render_png import render_page_png
        render_page_png(deck, page_index, preview, scale=2.0)
    except Exception as e:
        logger.warning('[Slides:patch] page %d preview re-render failed: %s',
                       page_index + 1, e)

    import glob as _glob
    from lib.slides.export_pptx import export_pptx
    existing = _glob.glob(os.path.join(deck_dir, '*.pptx'))
    out_path = existing[0] if existing else os.path.join(deck_dir,
                                                         'deck.pptx')
    try:
        export_pptx(deck, out_path)
    except Exception as e:
        write_text_atomic(page_abs, original_text)
        return {'ok': False,
                'errors': [f'export failed (page restored): {e}'],
                'changes': changes}
    logger.info('[Slides:patch] page %d: %d op(s) applied → %s',
                page_index + 1, len(changes), out_path)
    return {'ok': True, 'changes': changes, 'errors': [],
            'preview': preview, 'pptx_path': out_path,
            'layout_checked': layout_checked}
