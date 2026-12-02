"""lib/slides/pptd.py — PPTD model, parser, theme resolution & validation (single-path pure Rust)."""

from __future__ import annotations

from dataclasses import dataclass, field
import os
import re

from lib.log import get_logger
from lib.slides._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ['PPTDError', 'Deck', 'Page', 'parse_deck', 'parse_page_text', 'validate_deck',
           'resolve_color', 'text_style', 'table_style', 'resolve_media',
           'chart_font_family',
           'DEFAULT_TEXT_STYLE', 'ELEMENT_TYPES', 'SHAPES_KNOWN']

DEFAULT_SIZE = (1280, 720)                    # 16:9, 1px = 1pt
ELEMENT_TYPES = ('text', 'shape', 'line', 'image', 'icon', 'table', 'chart')
CHART_TYPES = ('bar', 'column', 'line', 'pie', 'area', 'doughnut', 'radar')

SHAPES_KNOWN = frozenset({
    'rect', 'roundRect', 'ellipse', 'triangle', 'diamond', 'homePlate',
    'chevron', 'donut', 'star5', 'rightArrow', 'leftArrow', 'upArrow',
    'downArrow', 'leftRightArrow', 'pentagon', 'hexagon', 'parallelogram',
    'trapezoid', 'cross', 'ring', 'heart', 'lightningBolt', 'cloud',
    'bracePair', 'bracketPair', 'wedgeRectCallout', 'wedgeRoundRectCallout',
    'round1Rect', 'round2SameRect', 'custom',
})

DEFAULT_TEXT_STYLE = {
    'color': '#000000', 'fontSize': 18, 'fontFamily': 'MiSans',
    'bold': False, 'italic': False, 'lineHeight': 1.0, 'letterSpacing': 0,
    'marginTop': 0,
}

WCAG_TEXT_CONTRAST = 4.5
WCAG_NON_TEXT_CONTRAST = 3.0
CHART_PALETTE_TOKENS = (('$primary', '#16283C'), ('$accent', '#C0652B'),
                        ('$muted', '#6B7280'), ('$ink', '#1B2430'))

_HEX_RE = re.compile(r'^#(?:[0-9a-fA-F]{6}|[0-9a-fA-F]{8})$')
_TOKEN_RE = re.compile(r'^\$([A-Za-z0-9_-]+)$')


class PPTDError(Exception):
    """A malformed PPTD project (parse-time, total failure)."""


@dataclass
class Page:
    path: str                                   # deck-relative, e.g. pages/1.page
    page_type: str = 'content'
    background: dict = field(default_factory=lambda: {
        'type': 'solid', 'color': '#FFFFFF'})
    elements: list = field(default_factory=list)
    notes: str = ''
    raw: dict = field(default_factory=dict)
    motion: dict | None = None                  # lib.slides.motion vocabulary


@dataclass
class Deck:
    title: str
    size: tuple
    theme: dict
    pages: list
    root: str                                   # absolute deck directory
    manifest_path: str = ''

    @property
    def width(self) -> int:
        return int(self.size[0])

    @property
    def height(self) -> int:
        return int(self.size[1])


# ── Parsing (thin YAML file-loading edge) ─────────────────

def _load_yaml(path: str) -> dict:
    try:
        import yaml
    except ImportError as e:                    # pragma: no cover
        raise PPTDError('PyYAML is required for PPTD parsing') from e
    try:
        with open(path, encoding='utf-8') as f:
            text = f.read()
    except OSError as e:
        raise PPTDError(f'cannot read {path}: {e}') from e
    try:
        value = yaml.safe_load(text)
    except yaml.YAMLError as e:
        raise PPTDError(f'invalid YAML in {path}: {e}') from e
    if not isinstance(value, dict):
        raise PPTDError(f'expected a YAML mapping in {path}')
    return value


def _safe_rel(root: str, rel: str) -> str:
    """Deck-contained relative path → absolute. Rejects escapes."""
    return str(_rust_call('slides_pptd_safe_rel', {
        'root': str(root or ''),
        'rel': rel,
    }, sanitize=True))


def parse_page_text(text: str, *, path: str) -> Page:
    """Parse a page candidate through the same authoring model as disk pages."""
    import yaml
    try:
        data = yaml.safe_load(text)
    except yaml.YAMLError as exc:
        raise PPTDError(f'invalid page YAML: {path}: {exc}') from exc
    return _page_from_data(data, path=path)


def table_rows(element: dict) -> list:
    """Normalize a table's rows so every cell is a dict."""
    return list(_rust_call(
        'slides_pptd_table_rows', {'element': element}, sanitize=True))


def _page_from_data(data, *, path: str) -> Page:
    if not isinstance(data, dict):
        raise PPTDError(f'page must be a mapping: {path}')
    if not isinstance(data.get('elements') or [], list):
        raise PPTDError(f'page elements must be an array: {path}')
    try:
        from lib.slides.components import expand_page_components
        elements = expand_page_components(data)
    except ValueError as exc:
        raise PPTDError(f'invalid page component in {path}: {exc}') from exc
    raw = dict(data)
    raw.pop('components', None)
    raw['elements'] = elements
    return Page(
        path=path,
        page_type=str(data.get('pageType') or 'content'),
        background=data.get('background') or {'type': 'solid', 'color': '#FFFFFF'},
        elements=elements,
        notes=str(data.get('notes') or ''),
        raw=raw,
        motion=data.get('motion'),
    )


def parse_deck(manifest_path: str) -> Deck:
    """Parse a ``.pptd`` manifest + all referenced page files into a Deck."""
    manifest_path = os.path.abspath(os.path.expanduser(manifest_path))
    if os.path.isdir(manifest_path):
        found = sorted(
            os.path.join(dp, f)
            for dp, _dn, fn in os.walk(manifest_path) for f in fn
            if f.endswith('.pptd'))
        if len(found) != 1:
            raise PPTDError(
                f'expected exactly one .pptd under {manifest_path}, '
                f'found {len(found)}')
        manifest_path = found[0]
    data = _load_yaml(manifest_path)
    if str(data.get('version')) != 'v2':
        raise PPTDError('deck requires version: v2')
    size = data.get('size') or list(DEFAULT_SIZE)
    if (not isinstance(size, list) or len(size) != 2
            or not all(isinstance(v, (int, float)) and v > 0 for v in size)):
        raise PPTDError(f'size must be [width, height] positive: {size!r}')
    pages_list = data.get('pages')
    if not isinstance(pages_list, list) or not pages_list:
        raise PPTDError('deck must contain a non-empty pages list')

    root = os.path.dirname(manifest_path)
    pages: list = []
    for entry in pages_list:
        page_path = _safe_rel(root, str(entry))
        if not os.path.isfile(page_path):
            raise PPTDError(f'missing page file: {entry}')
        pages.append(_page_from_data(_load_yaml(page_path), path=str(entry)))
    return Deck(
        title=str(data.get('title')
                  or os.path.splitext(os.path.basename(manifest_path))[0]),
        size=(int(size[0]), int(size[1])),
        theme=data.get('theme') or {},
        pages=pages,
        root=root,
        manifest_path=manifest_path,
    )


def resolve_media(deck: Deck, src: str) -> str:
    """A media reference → an absolute local path or an http(s) URL."""
    return str(_rust_call('slides_pptd_resolve_media', {
        'deck_root': str(deck.root or ''),
        'src': src,
    }, sanitize=True))


# ── Theme resolution & WCAG contrast (pure Rust) ──────────

def resolve_color(value, theme: dict, default: str = '') -> str:
    """Resolve a Color field: ``$token`` → theme color; HEX6/HEX8 passthrough."""
    return str(_rust_call('slides_pptd_resolve_color', {
        'value': value,
        'theme': theme or {},
        'default': str(default or ''),
    }, sanitize=True))


def text_style(content: dict, theme: dict) -> dict:
    """Merge a TextContent's effective style (theme style → inline fields)."""
    return dict(_rust_call('slides_pptd_text_style', {
        'content': content or {},
        'theme': theme or {},
    }, sanitize=True))


def contrast_ratio(first: str, second: str) -> float:
    """WCAG contrast ratio of two ``#RRGGBB[AA]`` colours (alpha ignored)."""
    return float(_rust_call('slides_pptd_contrast_ratio', {
        'first': str(first or ''),
        'second': str(second or ''),
    }))


def element_backdrop_color(page, element: dict, theme: dict) -> str:
    """Colour behind ``element``."""
    return str(_rust_call('slides_pptd_element_backdrop_color', {
        'page_background': getattr(page, 'background', None),
        'page_elements': list(getattr(page, 'elements', None) or []),
        'element': element,
        'theme': theme or {},
    }, sanitize=True))


def readable_text_colors(theme: dict, backdrop: str) -> tuple[str, str]:
    """(text, secondary text) colours for labels drawn on ``backdrop``."""
    res = _rust_call('slides_pptd_readable_text_colors', {
        'theme': theme or {},
        'backdrop': str(backdrop or ''),
    }, sanitize=True)
    return (str(res[0]), str(res[1]))


def chart_series_palette(theme: dict, backdrop: str) -> list:
    """Default series colours for a chart drawn on ``backdrop``."""
    return list(_rust_call('slides_pptd_chart_series_palette', {
        'theme': theme or {},
        'backdrop': str(backdrop or ''),
    }, sanitize=True))


def shared_value_max(page, element: dict) -> float | None:
    """The value-axis maximum ``element`` shares with its peer charts."""
    res = _rust_call('slides_pptd_shared_value_max', {
        'page_elements': list(getattr(page, 'elements', None) or []),
        'element': element,
    }, sanitize=True)
    return None if res is None else float(res)


def chart_font_family(theme: dict) -> str:
    """Chart labels use the canonical body face in both renderings and subsets."""
    from lib.design_sys.fonts import canonical_font_family

    family = text_style({'style': '$body'}, theme).get('fontFamily')
    if isinstance(family, dict):
        family = family.get('ea') or family.get('latin')
    return canonical_font_family(family, fallback=DEFAULT_TEXT_STYLE['fontFamily'])


def cell_content(cell) -> dict:
    """A table cell's effective content, unifying flat and nested forms."""
    return dict(_rust_call(
        'slides_pptd_cell_content', {'cell': cell}, sanitize=True))


def table_style(style_ref, theme: dict) -> dict:
    """Resolve and normalise a Table.style reference or inline dict."""
    return dict(_rust_call('slides_pptd_table_style', {
        'style_ref': style_ref,
        'theme': theme or {},
    }, sanitize=True))


# ── Validation (pure Rust) ────────────────────────────────

def validate_deck(deck: Deck) -> list:
    """Zero-LLM findings for a parsed deck. Empty = clean."""
    payload = {
        'deck': {
            'title': deck.title,
            'size': [deck.width, deck.height],
            'theme': deck.theme or {},
            'root': deck.root,
            'pages': [
                {
                    'path': p.path,
                    'pageType': p.page_type,
                    'background': p.background,
                    'elements': p.elements,
                    'motion': p.motion,
                }
                for p in deck.pages
            ],
        }
    }
    return list(_rust_call('slides_pptd_validate_deck', payload, sanitize=True))
