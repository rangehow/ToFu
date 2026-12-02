"""lib/motion_video/_subtitle.py — Burn-in subtitle geometry (Rust-backed; thin fc-match/FreeType I/O)."""

from __future__ import annotations

import os
import re

from lib.log import get_logger
from lib.slides._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ['SubtitleStyle', 'style_for_frame', 'wrap_line', 'build_ass',
           'safe_box', 'measure_advance', 'SUBTITLE_STYLE_KEYS',
           'apply_style_overrides', 'MAX_LINES_PER_CUE']

MAX_LINES_PER_CUE = 3
SUBTITLE_STYLE_KEYS = frozenset(
    ('font_scale', 'font_px', 'margin_v', 'outline', 'font_name'))


class SubtitleStyle:
    """Resolved burn-in geometry for ONE frame size."""

    __slots__ = ('width', 'height', 'font_px', 'margin_x', 'margin_v',
                 'outline', 'font_name', 'font_file')

    def __init__(self, width: int, height: int, *, font_name: str = '',
                 font_file: str = ''):
        spec = _rust_call('motion_subtitle_style_geometry', {
            'width': int(width),
            'height': int(height),
            'font_name': str(font_name or ''),
            'font_file': str(font_file or ''),
        })
        self.width = int(spec['width'])
        self.height = int(spec['height'])
        self.font_px = int(spec['font_px'])
        self.margin_x = int(spec['margin_x'])
        self.margin_v = int(spec['margin_v'])
        self.outline = int(spec['outline'])
        self.font_name = str(spec['font_name'])
        self.font_file = str(spec['font_file'])

    @classmethod
    def _from_dict(cls, spec: dict) -> 'SubtitleStyle':
        obj = cls.__new__(cls)
        obj.width = int(spec['width'])
        obj.height = int(spec['height'])
        obj.font_px = int(spec['font_px'])
        obj.margin_x = int(spec['margin_x'])
        obj.margin_v = int(spec['margin_v'])
        obj.outline = int(spec['outline'])
        obj.font_name = str(spec['font_name'])
        obj.font_file = str(spec['font_file'])
        return obj

    def _to_dict(self) -> dict:
        return {
            'width': self.width,
            'height': self.height,
            'font_px': self.font_px,
            'margin_x': self.margin_x,
            'margin_v': self.margin_v,
            'outline': self.outline,
            'font_name': self.font_name,
            'font_file': self.font_file,
        }

    @property
    def usable_px(self) -> int:
        """Horizontal room a wrapped line may occupy."""
        return self.width - 2 * self.margin_x

    def __repr__(self) -> str:  # pragma: no cover - diagnostic only
        return (f'SubtitleStyle({self.width}x{self.height}, '
                f'font_px={self.font_px}, margin_x={self.margin_x}, '
                f'font={self.font_name!r})')


def safe_box(width: int, height: int) -> tuple[int, int]:
    """``(left, right)`` x-bounds burned ink must stay within."""
    left, right = _rust_call('motion_subtitle_safe_box', {
        'width': int(width),
        'height': int(height),
    })
    return int(left), int(right)


def _resolve_cjk_font() -> tuple[str, str]:
    """``(family, file)`` of a font that actually covers CJK, via fontconfig."""
    import subprocess
    from lib.motion_video._env import build_render_env
    try:
        out = subprocess.run(
            ['fc-match', '-s', 'Sans:charset=6c49', '-f', '%{file}\t%{family}\n'],
            capture_output=True, text=True, timeout=20,
            env=build_render_env())
    except Exception as e:
        logger.debug('[Subtitle] fc-match unavailable: %s', e)
        return 'Sans', ''
    for line in (out.stdout or '').splitlines():
        if '\t' not in line:
            continue
        path, family = line.split('\t', 1)
        if not os.path.isfile(path):
            continue
        fam = family.split(',')[0].strip()
        if fam:
            return fam, path
    return 'Sans', ''


def style_for_frame(width: int, height: int) -> SubtitleStyle:
    """The style contract for a frame size (resolves a CJK-capable face)."""
    family, path = _resolve_cjk_font()
    st = SubtitleStyle(width, height, font_name=family, font_file=path)
    logger.info('[Subtitle] style for %dx%d: font=%r size=%dpx margin_x=%dpx '
                'usable=%dpx', width, height, st.font_name, st.font_px,
                st.margin_x, st.usable_px)
    return st


def apply_style_overrides(style: SubtitleStyle,
                          overrides: dict) -> SubtitleStyle:
    """Return a NEW SubtitleStyle with validated user overrides applied."""
    spec = _rust_call('motion_subtitle_apply_style_overrides', {
        'style': style._to_dict(),
        'overrides': overrides,
    })
    return SubtitleStyle._from_dict(spec)


def measure_advance(text: str, style: SubtitleStyle):
    """Advance width of ``text`` in px at the style's size, or None."""
    if not style.font_file:
        return None
    try:
        from PIL import ImageFont
        font = ImageFont.truetype(style.font_file, style.font_px)
        return font.getlength(text)
    except Exception as e:
        logger.debug('[Subtitle] advance measure failed: %s', e)
        return None


_DEFAULT_MEASURE_ADVANCE = measure_advance


def _fallback_display_width(text: str, style: SubtitleStyle) -> float:
    """Character-class width estimate, used only when FreeType is unavailable."""
    return float(_rust_call('motion_subtitle_fallback_display_width', {
        'text': text or '',
        'font_px': int(style.font_px),
    }))


def _break_oversized(token: str, budget: float, width) -> list[str]:
    chunks: list[str] = []
    rest = token
    while width(rest) > budget and len(rest) > 1:
        lo, hi = 1, len(rest)
        while lo < hi:
            mid = (lo + hi + 1) // 2
            if width(rest[:mid]) <= budget:
                lo = mid
            else:
                hi = mid - 1
        chunks.append(rest[:lo])
        rest = rest[lo:]
    chunks.append(rest)
    return chunks


def wrap_line(text: str, style: SubtitleStyle) -> list[str]:
    """Break ``text`` into lines that fit ``style.usable_px``."""
    text = (text or '').strip()
    if not text:
        return []
    if measure_advance is _DEFAULT_MEASURE_ADVANCE and not style.font_file:
        return list(_rust_call('motion_subtitle_wrap_line_fallback', {
            'text': text,
            'font_px': int(style.font_px),
            'usable_px': float(style.usable_px),
        }))
    budget = style.usable_px

    def width(s: str) -> float:
        got = measure_advance(s, style)
        return got if got is not None else _fallback_display_width(s, style)

    tokens = re.findall(r'[A-Za-z0-9][A-Za-z0-9._+\-]*|\s+|.', text)
    lines: list[str] = []
    cur = ''
    for tok in tokens:
        if tok.isspace():
            if cur:
                cur += ' '
            continue
        if width(tok) > budget:
            if cur.strip():
                lines.append(cur.rstrip())
                cur = ''
            pieces = _break_oversized(tok, budget, width)
            lines.extend(pieces[:-1])
            cur = pieces[-1]
            continue
        cand = cur + tok
        if cur and width(cand) > budget:
            lines.append(cur.rstrip())
            cur = tok
        else:
            cur = cand
    if cur.strip():
        lines.append(cur.rstrip())
    return lines


_DEFAULT_WRAP_LINE = wrap_line


def _ass_escape(text: str) -> str:
    """Escape a cue for the ASS Dialogue field (which is newline-delimited)."""
    return str(_rust_call('motion_subtitle_ass_escape', {'text': text or ''}))


def _ass_time(seconds: float) -> str:
    """``H:MM:SS.cc`` — the ASS timestamp format (centiseconds)."""
    return str(_rust_call('motion_subtitle_ass_time', {'seconds': float(seconds)}))


def build_ass(cues, width: int, height: int, *,
              style: SubtitleStyle | None = None) -> tuple[str, list[str]]:
    """Render cues into a full ASS document bound to the real frame geometry."""
    st = style or style_for_frame(width, height)
    use_rust_wrap = (
        wrap_line is _DEFAULT_WRAP_LINE
        and measure_advance is _DEFAULT_MEASURE_ADVANCE
        and not st.font_file
    )
    payload_cues = []
    for start, end, text in cues:
        item = {'start': float(start), 'end': float(end), 'text': str(text or '')}
        if not use_rust_wrap:
            item['lines'] = wrap_line(text, st)
        payload_cues.append(item)
    res = _rust_call('motion_subtitle_build_ass_from_cues', {
        'cues': payload_cues,
        'style': st._to_dict(),
    })
    warnings = list(res.get('warnings') or [])
    for w in warnings:
        logger.warning('[Subtitle] %s', w)
    return str(res.get('ass') or ''), warnings
