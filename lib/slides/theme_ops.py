"""lib/slides/theme_ops.py — deck-level deterministic restyling (single-path pure Rust)."""

from __future__ import annotations

import os

from lib.log import get_logger
from lib.slides._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ['build_theme_tokens', 'stage_theme_fonts', 'apply_deck_theme',
           'apply_deck_palette', 'apply_deck_fonts', 'apply_deck_restyle',
           'PALETTE_SLOTS', 'FONT_STYLE_ROLES']

PALETTE_SLOTS = frozenset(
    ('bg', 'ink', 'primary', 'accent', 'muted', 'hairline'))
FONT_STYLE_ROLES = frozenset(('title', 'body', 'caption', 'bignum'))


def stage_theme_fonts(theme) -> list:
    """Pre-warm every weight of a theme's display/body/latin faces."""
    import lib.design_sys.fonts as _fonts
    staged = []
    for role in ('display', 'body', 'latin'):
        face = _fonts.get_font(theme.fonts.get(role, ''))
        if face:
            for src in face.sources:
                if _fonts.ensure_font(face.id, src.weight):
                    staged.append(f'{face.id}-w{src.weight}')
    return staged


def build_theme_tokens(theme) -> dict:
    """The manifest ``theme`` block for a curated Theme."""
    import lib.design_sys.fonts as _fonts
    display_f = _fonts.get_font(theme.fonts['display'])
    body_f = _fonts.get_font(theme.fonts['body'])
    latin_f = _fonts.get_font(theme.fonts['latin'])
    return dict(_rust_call('slides_theme_build_tokens', {
        'colors': dict(theme.colors),
        'display_family': display_f.family if display_f else 'MiSans',
        'body_family': body_f.family if body_f else 'MiSans',
        'latin_family': latin_f.family if latin_f else 'MiSans',
    }))


def _valid_palette_value(value) -> bool:
    return bool(_rust_call(
        'slides_theme_valid_palette_value', {'value': value}, sanitize=True))


def _rewrite_manifest(deck_dir: str, mutate, change_desc: dict) -> dict:
    """Parse → mutate the manifest theme block → validate → render → export."""
    import yaml
    from lib.json_store import write_text_atomic
    from lib.slides.pptd import parse_deck, validate_deck

    manifest_path = os.path.join(deck_dir, 'deck.pptd')
    try:
        with open(manifest_path, encoding='utf-8') as f:
            original_text = f.read()
        data = yaml.safe_load(original_text)
    except Exception as e:
        logger.debug('rewrite manifest failed: %s', e)
        return {'ok': False, 'errors': [f'manifest unreadable: {e}']}
    if not isinstance(data, dict):
        return {'ok': False, 'errors': ['manifest is not a YAML mapping']}

    try:
        mutate(data)
    except Exception as e:
        logger.debug('rewrite manifest failed: %s', e)
        return {'ok': False, 'errors': [str(e)]}
    new_text = yaml.safe_dump(data, allow_unicode=True, sort_keys=False,
                              width=120)
    write_text_atomic(manifest_path, new_text)
    try:
        deck = parse_deck(manifest_path)
    except Exception as e:
        write_text_atomic(manifest_path, original_text)
        return {'ok': False, 'errors': [f're-parse failed (restored): {e}']}
    findings = validate_deck(deck)
    if findings:
        write_text_atomic(manifest_path, original_text)
        return {'ok': False,
                'errors': [f'validation: {f}' for f in findings[:8]]}

    try:
        from lib.slides.render_png import render_previews
        render = render_previews(deck, os.path.join(deck_dir, 'preview'),
                                 scale=2.0)
        if render.get('failed'):
            logger.warning('[Slides:restyle] %d preview(s) failed to '
                           're-render', len(render['failed']))
    except Exception as e:
        logger.warning('[Slides:restyle] preview re-render failed: %s', e)

    import glob as _glob
    from lib.slides.export_pptx import export_pptx
    existing = _glob.glob(os.path.join(deck_dir, '*.pptx'))
    out_path = existing[0] if existing else os.path.join(deck_dir,
                                                         'deck.pptx')
    try:
        export_pptx(deck, out_path)
    except Exception as e:
        write_text_atomic(manifest_path, original_text)
        return {'ok': False,
                'errors': [f'export failed (manifest restored): {e}']}
    logger.info('[Slides:restyle] %s → %s', change_desc, out_path)
    return {'ok': True, 'changes': [change_desc], 'errors': [],
            'pptx_path': out_path}


def _apply_mutation(data: dict, *, theme_tokens=None, colors=None,
                    resolved_fonts=None) -> None:
    updated = _rust_call('slides_theme_apply_manifest_mutation', {
        'manifest': data,
        'theme_tokens': theme_tokens,
        'colors': colors,
        'resolved_fonts': resolved_fonts,
    }, sanitize=True)
    data.clear()
    data.update(updated)


def apply_deck_theme(deck_dir: str, theme_id: str) -> dict:
    """Bind a different curated theme (palette + typefaces + table defaults)."""
    from lib.design_sys.themes import get_theme, list_themes
    theme = get_theme(str(theme_id or '').strip())
    if theme is None:
        known = [t.id for t in list_themes()]
        return {'ok': False,
                'errors': [f'unknown theme_id {theme_id!r}; available: '
                           f'{", ".join(known)}'],
                'available_themes': known}
    stage_theme_fonts(theme)
    tokens = build_theme_tokens(theme)
    return _rewrite_manifest(
        deck_dir,
        lambda data: _apply_mutation(data, theme_tokens=tokens),
        {'op': 'set_theme', 'kind': 'theme', 'before': '', 'after': theme.id},
    )


def apply_deck_palette(deck_dir: str, colors: dict) -> dict:
    """Override individual palette slots with hex colors."""
    errs = _rust_call('slides_theme_validate_palette_colors', {
        'colors': colors,
        'enforce_max': True,
    }, sanitize=True)
    if errs:
        return {'ok': False, 'errors': list(errs)}
    return _rewrite_manifest(
        deck_dir,
        lambda data: _apply_mutation(data, colors=colors),
        {'op': 'set_palette', 'kind': 'theme', 'before': '',
         'after': dict(colors)},
    )


def apply_deck_fonts(deck_dir: str, fonts: dict) -> dict:
    """Swap typefaces per textStyle role (title/body/caption/bignum)."""
    import lib.design_sys.fonts as _fonts
    errs = _rust_call('slides_theme_validate_font_roles', {
        'fonts': fonts,
        'require_non_empty': True,
    }, sanitize=True)
    if errs:
        return {'ok': False, 'errors': list(errs)}
    resolved: dict[str, str] = {}
    for role, ref in fonts.items():
        face = _fonts.resolve_font(str(ref or '').strip())
        if face is None:
            return {'ok': False,
                    'errors': [f'font role {role}: unknown face {ref!r} '
                               '(registry id or family name)']}
        for src in face.sources:
            _fonts.ensure_font(face.id, src.weight)
        resolved[role] = face.family
    return _rewrite_manifest(
        deck_dir,
        lambda data: _apply_mutation(data, resolved_fonts=resolved),
        {'op': 'set_fonts', 'kind': 'theme', 'before': '',
         'after': dict(resolved)},
    )


def apply_deck_restyle(deck_dir: str, *, theme_id: str = '',
                       colors: dict | None = None,
                       fonts: dict | None = None) -> dict:
    """One restyle call: theme first, then palette overrides, then fonts."""
    from lib.design_sys.themes import get_theme, list_themes
    import lib.design_sys.fonts as _fonts

    theme = None
    if theme_id:
        theme = get_theme(str(theme_id).strip())
        if theme is None:
            known = [t.id for t in list_themes()]
            return {'ok': False,
                    'errors': [f'unknown theme_id {theme_id!r}; available: '
                               f'{", ".join(known)}'],
                    'available_themes': known}
        stage_theme_fonts(theme)
    if colors:
        errs = _rust_call('slides_theme_validate_palette_colors', {
            'colors': colors,
            'enforce_max': False,
        }, sanitize=True)
        if errs:
            return {'ok': False, 'errors': list(errs)}
    resolved_fonts: dict[str, str] = {}
    if fonts:
        errs = _rust_call('slides_theme_validate_font_roles', {
            'fonts': fonts,
            'require_non_empty': False,
        }, sanitize=True)
        if errs:
            return {'ok': False, 'errors': list(errs)}
        for role, ref in fonts.items():
            face = _fonts.resolve_font(str(ref or '').strip())
            if face is None:
                return {'ok': False,
                        'errors': [f'font role {role}: unknown face {ref!r} '
                                   '(registry id or family name)']}
            for src in face.sources:
                _fonts.ensure_font(face.id, src.weight)
            resolved_fonts[role] = face.family
    if theme is None and not colors and not resolved_fonts:
        return {'ok': False,
                'errors': ['restyle needs theme_id, colors, or fonts']}

    changes: list = []
    tokens = None
    if theme is not None:
        tokens = build_theme_tokens(theme)
        changes.append({'op': 'set_theme', 'kind': 'theme',
                        'before': '', 'after': theme.id})
    if colors:
        changes.append({'op': 'set_palette', 'kind': 'theme',
                        'before': '', 'after': dict(colors)})
    if resolved_fonts:
        changes.append({'op': 'set_fonts', 'kind': 'theme',
                        'before': '', 'after': dict(resolved_fonts)})

    result = _rewrite_manifest(
        deck_dir,
        lambda data: _apply_mutation(
            data, theme_tokens=tokens, colors=colors or None,
            resolved_fonts=resolved_fonts or None),
        {'op': 'restyle', 'kind': 'theme', 'before': '', 'after': ''},
    )
    if result.get('ok'):
        result['changes'] = changes
    return result
