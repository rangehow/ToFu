"""lib/slides/richtext.py — PPTD rich text → paragraph/run model (single-path pure Rust)."""

from __future__ import annotations

from dataclasses import dataclass, field
import re

from lib.slides._rust_bridge import call as _rust_call

__all__ = ['Run', 'Paragraph', 'parse_rich_text']


@dataclass
class Run:
    text: str
    bold: bool = False
    italic: bool = False
    underline: bool = False
    strike: bool = False
    sup: bool = False
    sub: bool = False
    color: str = ''                 # resolved hex or ''
    font_size: float = 0.0          # pt override or 0
    font_family: str = ''
    background: str = ''
    link: str = ''


@dataclass
class Paragraph:
    runs: list = field(default_factory=list)
    align: str = ''                 # left/center/right/justify (or '')
    line_height: float = 0.0        # multiple (0 = inherit)
    line_height_px: float = 0.0
    margin_top: float = 0.0
    margin_left: float = 0.0
    list_kind: str = ''             # 'ul' / 'ol' / ''
    list_index: int = 0             # 1-based within its list


#: Text containing any of these tags is rich text; anything else is plain
#: lines. The HTML preview uses this same test, so both renderings agree on
#: whether ``a<br/>b`` is a line break or literal characters.
RICH_MARKUP_RE = re.compile(
    r'</?(?:p|span|strong|em|u|s|sup|sub|a|ul|ol|li|br|b|i)\b')


def parse_rich_text(text: str, theme: dict) -> list:
    """Rich text string → [Paragraph]. Plain text (no tags) → one <p> per
    line; an empty input yields []."""
    raw = _rust_call('slides_richtext_parse', {
        'text': text,
        'theme': theme or {},
    }, sanitize=True)
    return [
        Paragraph(
            runs=[
                Run(
                    text=str(r.get('text') or ''),
                    bold=bool(r.get('bold', False)),
                    italic=bool(r.get('italic', False)),
                    underline=bool(r.get('underline', False)),
                    strike=bool(r.get('strike', False)),
                    sup=bool(r.get('sup', False)),
                    sub=bool(r.get('sub', False)),
                    color=str(r.get('color') or ''),
                    font_size=float(r.get('font_size') or 0.0),
                    font_family=str(r.get('font_family') or ''),
                    background=str(r.get('background') or ''),
                    link=str(r.get('link') or ''),
                )
                for r in (p.get('runs') or [])
            ],
            align=str(p.get('align') or ''),
            line_height=float(p.get('line_height') or 0.0),
            line_height_px=float(p.get('line_height_px') or 0.0),
            margin_top=float(p.get('margin_top') or 0.0),
            margin_left=float(p.get('margin_left') or 0.0),
            list_kind=str(p.get('list_kind') or ''),
            list_index=int(p.get('list_index') or 0),
        )
        for p in raw
    ]
