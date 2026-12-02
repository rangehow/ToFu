"""lib/slides/render_html.py — PPTD → HTML renderer (single-path pure Rust)."""

from __future__ import annotations

from lib.log import get_logger
from lib.slides._rust_bridge import call as _rust_call
from lib.slides.pptd import DEFAULT_TEXT_STYLE, Deck, Page, chart_font_family

logger = get_logger(__name__)

__all__ = ['render_page_html', 'render_deck_html', 'collect_families']

ARROWHEAD_LENGTH = 8.0

#: Minimal FontAwesome-style solid glyph paths shared with export_pptx.
_ICON_PATHS = {
    'fas:lightbulb': 'M272 96c-78.6 0-144 64.5-144 144 0 45.3 21.8 86.7 56 112l0 32c0 8.8 7.2 16 16 16l96 0c8.8 0 16-7.2 16-16l0-32c34.2-25.3 56-66.7 56-112 0-79.5-65.4-144-144-144zM208 416l0 16c0 26.5 21.5 48 48 48s48-21.5 48-48l0-16-96 0z',
    'fas:check': 'M441 103c9.4 9.4 9.4 24.6 0 33.9L209 369c-9.4 9.4-24.6 9.4-33.9 0L7 201c-9.4-9.4-9.4-24.6 0-33.9s24.6-9.4 33.9 0l151 151L407 103c9.4-9.4 24.6-9.4 33.9 0z',
    'fas:star': 'M256 23l70 162 178 14-136 114 40 174-152-100-152 100 40-174L-12 199l178-14z',
    'fas:rocket': 'M224 32c-89 26-152 118-152 224l48 32 24 88 48 32c40 8 80 8 120 0l48-32 24-88 48-32c0-106-63-198-152-224zm32 192a40 40 0 1 0 0-80 40 40 0 0 0 0 80zM96 384l-64 96 96-64z',
    'fas:gear': 'M256 168a88 88 0 1 0 0 176 88 88 0 0 0 0-176zm0-40a128 128 0 1 1 0 256 128 128 0 0 1 0-256zm-24-96h48l8 56 40 16 48-24 24 40-32 40 8 40 56 16v48l-56 16-8 40 32 40-24 40-48-24-40 16-8 56h-48l-8-56-40-16-48 24-24-40 32-40-8-40-56-16v-48l56-16 8-40-32-40 24-40 48 24 40-16z',
    'fas:shield': 'M256 0l192 80v160c0 120-80 224-192 272C144 464 64 360 64 240V80z',
    'fas:users': 'M96 128a64 64 0 1 1 128 0 64 64 0 1 1 -128 0zm-96 256c0-53 43-96 96-96h128c53 0 96 43 96 96v32c0 35-29 64-64 64H96c-35 0-64-29-64-64zm288-256a48 48 0 1 1 96 0 48 48 0 1 1 -96 0z',
    'fas:book': 'M96 32h288c35 0 64 29 64 64v320c0 35-29 64-64 64H96c-35 0-64-29-64-64V96c0-35 29-64 64-64zm32 96v32h192v-32z',
    'fas:arrow-right': 'M438 239c9-9 9-25 0-34L310 77c-9-9-25-9-34 0s-9 25 0 34l71 71H48c-13 0-24 11-24 24s11 24 24 24h299l-71 71c-9 9-9 25 0 34s25 9 34 0l128-128z',
    'fas:chart-line': 'M64 64c0-18-14-32-32-32S0 46 0 64v320c0 53 43 96 96 96h352c18 0 32-14 32-32s-14-32-32-32H96c-18 0-32-14-32-32zm384 54c13-13 13-33 0-46s-33-13-46 0L288 186l-62-62c-13-13-33-13-46 0L76 228c-13 13-13 33 0 46s33 13 46 0l81-81 62 62c13 13 33 13 46 0z',
    'fas:globe': 'M256 0a256 256 0 1 0 0 512 256 256 0 0 0 0-512zm97 384c-29 8-61 12-97 12s-68-4-97-12c-9-32-15-76-15-128s6-96 15-128c29-8 61-12 97-12s68 4 97 12c9 32 15 76 15 128s-6 96-15 128z',
    'fas:heart': 'M256 480S32 360 32 192c0-71 55-128 124-128 44 0 83 23 100 58 17-35 56-58 100-58 69 0 124 57 124 128 0 168-224 288-224 288z',
    'fas:flag': 'M64 32c18 0 32 14 32 32v320c0 18-14 32-32 32S32 402 32 384V64c0-18 14-32 32-32zm64 32h256l-48 96 48 96H128z',
    'fas:lock': 'M144 128v64h160v-64c0-44-36-80-80-80s-80 36-80 80zm-64 64v64c-26 0-48 22-48 48v128c0 26 22 48 48 48h288c26 0 48-22 48-48V304c0-26-22-48-48-48v-64c0-71-57-128-128-128S80 121 80 192z',
    'fas:search': 'M368 208a160 160 0 1 0 -320 0 160 160 0 1 0 320 0zm-29 173l-83 83c-13 13-33 13-46 0s-13-33 0-46l83-83c13-13 33-13 46 0s13 33 0 46z',
}


def _gradient_css(fill: dict, theme: dict) -> str:
    return str(_rust_call('slides_render_html_gradient_css', {
        'fill': fill or {},
        'theme': theme or {},
    }, sanitize=True))


def _rich_html(raw: str, theme: dict) -> str:
    return str(_rust_call('slides_render_html_rich_html', {
        'text': str(raw or ''),
        'theme': theme or {},
    }, sanitize=True))


def _cell_style(cell: dict, row: int, col: int, rows: int, cols: int,
                tstyle: dict, theme: dict) -> dict:
    """The table style priority chain."""
    return dict(_rust_call('slides_render_html_cell_style', {
        'cell': cell,
        'row': int(row),
        'col': int(col),
        'rows': int(rows),
        'cols': int(cols),
        'tstyle': tstyle or {},
        'theme': theme or {},
    }, sanitize=True))


def _deck_font_payload(deck: Deck) -> dict:
    return {
        'theme': deck.theme or {},
        'pages': [{'elements': p.elements} for p in deck.pages],
    }


def _raw_families(deck: Deck) -> list[str]:
    return list(_rust_call('slides_render_html_collect_raw_families', {
        'deck': _deck_font_payload(deck),
    }, sanitize=True))


def collect_families(deck: Deck) -> set:
    """Every fontFamily the deck references (for @font-face staging)."""
    from lib.design_sys.fonts import canonical_font_family
    fams: set = {DEFAULT_TEXT_STYLE['fontFamily']}
    for raw in _raw_families(deck):
        fams.add(canonical_font_family(raw, fallback='MiSans'))
    return fams


def _font_face_css(families: set, *, fetch_fonts: bool = True) -> str:
    """@font-face rules for every registry-known family (absolute file URLs)."""
    import lib.design_sys.fonts as _fonts
    rules = []
    for fam in sorted(families):
        face = _fonts.resolve_font(fam)
        if face is None:
            continue
        for src in face.sources:
            path = _fonts.ensure_font(face.id, src.weight, download=fetch_fonts)
            if not path:
                continue
            rules.append(
                f"@font-face {{ font-family: '{face.family}'; "
                f"src: url('file://{path}') format('{src.fmt}'); "
                f"font-weight: {src.weight}; font-style: normal; }}")
    return '\n'.join(rules)


def render_page_html(deck: Deck, page: Page, *, page_index: int = 0,
                     fetch_fonts: bool = True) -> str:
    """One page → a self-contained HTML document at deck geometry."""
    from lib.design_sys.fonts import canonical_font_family
    theme = deck.theme or {}
    raw_fams = _raw_families(deck)
    font_family_map = {
        raw: canonical_font_family(raw, fallback='MiSans')
        for raw in raw_fams
    }
    families = {DEFAULT_TEXT_STYLE['fontFamily']} | set(font_family_map.values())
    fonts_css = _font_face_css(families, fetch_fonts=fetch_fonts)
    res = _rust_call('slides_render_html_page', {
        'deck_width': deck.width,
        'deck_height': deck.height,
        'deck_root': deck.root,
        'theme': theme,
        'page': {
            'path': page.path,
            'background': page.background,
            'elements': page.elements,
        },
        'font_family_map': font_family_map,
        'chart_font': chart_font_family(theme),
        'fonts_css': fonts_css,
    }, sanitize=True)
    for warn in res.get('warnings') or []:
        logger.warning('[Slides] page %d render warning: %s', page_index + 1, warn)
    return str(res['html'])


def render_deck_html(deck: Deck) -> list:
    """Every page → [(page_index, html)]."""
    return [(i, render_page_html(deck, page, page_index=i))
            for i, page in enumerate(deck.pages)]
