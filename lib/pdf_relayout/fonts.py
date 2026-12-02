"""Installed-font resolution and glyph-accurate advances for re-layout."""

from __future__ import annotations

from dataclasses import dataclass
from functools import lru_cache
import os
from pathlib import Path
from typing import Iterable

from fontTools.ttLib import TTCollection, TTFont

from lib.server_boot._tail_bridge import call as _tail_call

from .typography import FONT_DIRECTORIES, FONT_FALLBACK_ORDER

_FONT_SUFFIXES = frozenset({'.ttf', '.otf', '.ttc'})


class FontEnvironmentError(RuntimeError):
    """No installed face can serve a requested script."""


@lru_cache(maxsize=4096)
def is_cjk_char(ch: str) -> bool:
    return bool(_tail_call('pdf_relayout.is_cjk_char', {'ch': ch}))


@dataclass(frozen=True, slots=True)
class FontFace:
    family: str
    path: str
    index: int = 0
    weight: str = 'regular'

    def covers(self, ch: str) -> bool:
        return ord(ch) in _font_data(self.path, self.index).cmap

    def advance_raw(self, ch: str) -> tuple[int, int]:
        data = _font_data(self.path, self.index)
        glyph = data.cmap.get(ord(ch))
        width = data.notdef_advance if glyph is None else data.advances.get(glyph, data.notdef_advance)
        return width, data.units_per_em

    def advance(self, ch: str, size_pt: float) -> float:
        width, units_per_em = self.advance_raw(ch)
        return width / units_per_em * size_pt

    @property
    def ascent_ratio(self) -> float:
        return _font_data(self.path, self.index).ascent_ratio


@dataclass(frozen=True, slots=True)
class _FontData:
    units_per_em: int
    cmap: dict[int, str]
    advances: dict[str, int]
    notdef_advance: int
    ascent_ratio: float


@lru_cache(maxsize=64)
def _font_data(path: str, index: int) -> _FontData:
    font = TTFont(path, fontNumber=index, lazy=True)
    try:
        cmap = dict(font.getBestCmap() or {})
        units_per_em = int(font['head'].unitsPerEm) or 1000
        advances = {glyph: metrics[0] for glyph, metrics in font['hmtx'].metrics.items()}
        notdef = advances.get('.notdef', units_per_em // 2)
        ascent = int(font['hhea'].ascent)
        if not ascent:
            os2 = font.get('OS/2')
            ascent = int(getattr(os2, 'sTypoAscender', 0) or 0) if os2 else 0
        ascent_ratio = max(0.7, min(1.4, ascent / units_per_em))
        return _FontData(units_per_em, cmap, advances, notdef, ascent_ratio)
    finally:
        font.close()


def _face_names(font: TTFont) -> tuple[str, str] | None:
    try:
        name = font['name']
        family = name.getDebugName(16) or name.getDebugName(1) or ''
        subfamily = name.getDebugName(17) or name.getDebugName(2) or ''
    except Exception:
        return None
    return (family.strip(), subfamily.strip()) if family else None


def _iter_candidate_faces(path: str, suffix: str) -> Iterable[tuple[int, TTFont]]:
    if suffix == '.ttc':
        collection = TTCollection(path, lazy=True)
        try:
            for index, font in enumerate(collection.fonts):
                yield index, font
        finally:
            collection.close()
        return
    font = TTFont(path, fontNumber=0, lazy=True)
    try:
        yield 0, font
    finally:
        font.close()


@lru_cache(maxsize=8)
def _build_index(directories: tuple[str, ...]) -> dict[str, dict[str, tuple[FontFace, ...]]]:
    candidates: list[dict[str, object]] = []
    for directory in directories:
        root = Path(directory).expanduser()
        if not root.is_dir():
            continue
        for current, _dirs, files in os.walk(root):
            for filename in files:
                suffix = Path(filename).suffix.casefold()
                if suffix not in _FONT_SUFFIXES:
                    continue
                path = str(Path(current) / filename)
                try:
                    for face_index, font in _iter_candidate_faces(path, suffix):
                        names = _face_names(font)
                        if names is not None:
                            candidates.append({
                                'family': names[0],
                                'subfamily': names[1],
                                'path': path,
                                'index': face_index,
                            })
                except Exception:
                    continue
    raw = _tail_call('pdf_relayout.build_font_index', {'candidates': candidates})
    return {
        fam: {
            wt: tuple(FontFace(**item) for item in faces)
            for wt, faces in weights.items()
        }
        for fam, weights in raw.items()
    }


def _directories_key(directories: Iterable[str] | None) -> tuple[str, ...]:
    raw = FONT_DIRECTORIES if directories is None else tuple(directories)
    return tuple(str(Path(item).expanduser()) for item in raw)


def missing_stack_families(directories: Iterable[str] | None = None) -> tuple[str, ...]:
    """Return ``stack:family`` entries whose family is not installed."""
    index = _build_index(_directories_key(directories))
    return tuple(_tail_call(
        'pdf_relayout.missing_stack_families',
        {'installed_families': list(index)},
    ))


class FontLibrary:
    """Per-solve resolver with a per-character face cache."""

    def __init__(self, directories: Iterable[str] | None = None) -> None:
        self._index = _build_index(_directories_key(directories))
        self._faces: dict[tuple[str, str], FontFace | None] = {}
        self._char_cache: dict[tuple[str, str, str], FontFace] = {}
        self.missing_glyphs: set[str] = set()

    def _pick(self, family: str, weight: str) -> FontFace | None:
        key = (family.casefold(), weight)
        if key in self._faces:
            return self._faces[key]
        weights = self._index.get(family.casefold(), {})
        face = None
        for cand in ((weight, 'regular') if weight == 'bold' else ('regular', 'bold')):
            faces = weights.get(cand)
            if faces:
                face = faces[0]
                break
        self._faces[key] = face
        return face

    def face_for_char(self, ch: str, style: str, weight: str) -> FontFace:
        cache_key = (ch, style, weight)
        cached = self._char_cache.get(cache_key)
        if cached is not None:
            return cached
        stack_key = 'cjk' if is_cjk_char(ch) else style
        families = FONT_FALLBACK_ORDER[stack_key]
        first: FontFace | None = None
        for family in families:
            face = self._pick(family, weight)
            if face is None:
                continue
            if first is None:
                first = face
            if face.covers(ch):
                self._char_cache[cache_key] = face
                return face
        if first is None:
            raise FontEnvironmentError(
                f'no installed font serves {ch!r} ({stack_key}); checked {families!r}'
            )
        self.missing_glyphs.add(ch)
        self._char_cache[cache_key] = first
        return first
