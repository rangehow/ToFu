"""lib/design_sys/themes.py — per-scenario themes + design bibles (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass
import os

from lib.error_envelope._rust_bridge import call as _call
from lib.log import get_logger

logger = get_logger(__name__)
__all__ = ['Theme', 'SCENARIOS', 'THEMES', 'BIBLE_INDEX', 'classify_scenario',
           'get_theme', 'list_themes', 'default_theme_id', 'design_bible_text',
           'theme_prompt_block']
_CATALOG_ATTRS = frozenset({'SCENARIOS', 'THEMES', '_THEMES_BY_ID', '_DEFAULT_BY_SCENARIO'})


@dataclass(frozen=True)
class Theme:
    id: str
    scenario: str
    label: str
    colors: dict
    fonts: dict
    mood: str = ''
    dark: bool = False


def _ensure_catalog() -> dict:
    g = globals()
    if 'THEMES' not in g:
        cat = _call('ds_themes_catalog')
        themes = tuple(Theme(**t) for t in cat['themes'])
        g['SCENARIOS'] = cat['scenarios']
        g['THEMES'] = themes
        g.setdefault('_THEMES_BY_ID', {t.id: t for t in themes})
        g.setdefault('_DEFAULT_BY_SCENARIO', dict(cat['default_by_scenario']))
    return g['_THEMES_BY_ID']


def __getattr__(name: str):
    if name in _CATALOG_ATTRS:
        _ensure_catalog()
        return globals()[name]
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


def get_theme(theme_id: str) -> Theme | None:
    return _ensure_catalog().get(theme_id)


def default_theme_id(scenario: str) -> str:
    return str(_call('ds_themes_default_id', {'scenario': scenario or ''}))


def list_themes(*, scenario: str = '') -> list:
    by_id = _ensure_catalog()
    return [by_id[tid] for tid in _call('ds_themes_list', {'scenario': scenario or ''}) if tid in by_id]


def classify_scenario(text: str) -> str:
    return str(_call('ds_themes_classify_scenario', {'text': text or ''}))


def _bible_dir() -> str:
    return os.path.join(os.path.dirname(os.path.abspath(__file__)), 'bibles')


def BIBLE_INDEX() -> dict:
    return dict(_call('ds_themes_bible_index', {'bible_dir': _bible_dir()}))


def design_bible_text(scenario: str, *, include_general: bool = True, limit: int = 0) -> str:
    res = _call('ds_themes_design_bible_text', {
        'scenario': scenario or '', 'bible_dir': _bible_dir(),
        'include_general': bool(include_general), 'limit': int(limit),
    })
    for warn in res.get('warnings') or ():
        logger.warning('[Themes] %s', warn)
    return str(res['text'])


def theme_prompt_block(theme: Theme, *, for_video: bool = False, staged_font_ids=None) -> str:
    return str(_call('ds_themes_prompt_block', {
        'theme': {'id': theme.id, 'label': theme.label, 'mood': theme.mood,
                  'colors': dict(theme.colors), 'fonts': dict(theme.fonts)},
        'for_video': bool(for_video),
        'staged_font_ids': None if staged_font_ids is None else list(staged_font_ids),
    }))
