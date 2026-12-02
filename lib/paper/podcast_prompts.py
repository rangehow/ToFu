"""lib/paper/podcast_prompts.py — podcast script generation prompts + vocab (Rust-backed single path)."""

from __future__ import annotations

from lib.paper._rust_bridge import call as _rust_call

_CONST_NAMES = (
    'PODCAST_MODES',
    'PODCAST_SEGMENT_LIMITS',
    'SCRIPT_SECTIONS',
    'ZH_ABBREV_WATCHLIST',
    'GREEK_SPOKEN_ZH',
    'MODE_LENGTH_ZH',
    'MODE_LENGTH_EN',
    'MAX_FIGURE_SEGMENTS',
)


def _load_constants() -> dict:
    raw = _rust_call('podcast_constants', {})
    return {
        'PODCAST_MODES': {k: tuple(v) for k, v in raw['PODCAST_MODES'].items()},
        'PODCAST_SEGMENT_LIMITS': dict(raw['PODCAST_SEGMENT_LIMITS']),
        'SCRIPT_SECTIONS': tuple(raw['SCRIPT_SECTIONS']),
        'ZH_ABBREV_WATCHLIST': dict(raw['ZH_ABBREV_WATCHLIST']),
        'GREEK_SPOKEN_ZH': dict(raw['GREEK_SPOKEN_ZH']),
        'MODE_LENGTH_ZH': {k: tuple(v) for k, v in raw['MODE_LENGTH_ZH'].items()},
        'MODE_LENGTH_EN': {k: tuple(v) for k, v in raw['MODE_LENGTH_EN'].items()},
        'MAX_FIGURE_SEGMENTS': int(raw['MAX_FIGURE_SEGMENTS']),
    }


def __getattr__(name: str):
    if name in _CONST_NAMES:
        loaded = _load_constants()
        globals().update(loaded)
        return loaded[name]
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


def build_script_prompt(*, lang: str, mode: str, title: str,
                        figure_list: str, report_text: str) -> str:
    """Render the script-generation prompt for ``lang`` ('zh'|'en')."""
    return _rust_call(
        'build_script_prompt',
        {
            'lang': lang,
            'mode': mode,
            'title': title or '',
            'figure_list': figure_list,
            'report_text': report_text,
        },
    )


def build_critic_prompt(*, lang: str, script_text: str, figure_list: str,
                        report_text: str) -> str:
    """Render the one-round critic-review prompt for ``lang``."""
    return _rust_call(
        'build_critic_prompt',
        {
            'lang': lang,
            'script_text': script_text,
            'figure_list': figure_list,
            'report_text': report_text,
        },
    )


__all__ = [
    'PODCAST_MODES',
    'PODCAST_SEGMENT_LIMITS',
    'SCRIPT_SECTIONS',
    'ZH_ABBREV_WATCHLIST',
    'GREEK_SPOKEN_ZH',
    'MODE_LENGTH_ZH',
    'MODE_LENGTH_EN',
    'MAX_FIGURE_SEGMENTS',
    'build_script_prompt',
    'build_critic_prompt',
]
