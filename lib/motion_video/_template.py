"""lib/motion_video/_template.py — Zero-LLM scene composition generator (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.slides._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ['render_scene_html', 'on_screen_capacity', 'fit_font_px',
           'scene_on_screen', 'FONT_PX_STEPS', 'MIN_FONT_PX', 'CAPTION_FONT_PX',
           'TEMPLATE_MARKER', 'is_template_composition', 'matches_template']

TEMPLATE_MARKER = 'data-tofu-composition="template-fallback"'
FONT_PX_STEPS = (120, 96, 76, 60, 46)
MIN_FONT_PX = FONT_PX_STEPS[-1]
CAPTION_FONT_PX = 76


def is_template_composition(html: str) -> bool:
    """True when ``html`` is the zero-LLM fallback card rather than authored."""
    return bool(_rust_call('motion_template_is_template', {'html': html or ''}))


def _normalise_for_compare(html: str) -> str:
    """Collapse whitespace and drop the marker so pre/post-marker cards match."""
    return str(_rust_call('motion_template_normalise_for_compare', {'html': html or ''}))


def _theme_colors(theme):
    if theme is None:
        return None
    return dict(theme.colors)


def matches_template(html: str, scene: dict, *, width: int = 1080,
                     height: int = 1440, duration: float | None = None,
                     scene_index: int = 1, total_scenes: int = 1,
                     theme=None) -> bool:
    """True when ``html`` IS this scene's fallback card, marker or not."""
    if not html:
        return False
    if is_template_composition(html):
        return True
    try:
        rebuilt = render_scene_html(
            scene, width=width, height=height, duration=duration,
            scene_index=scene_index, total_scenes=total_scenes, theme=theme)
    except Exception as e:
        logger.warning('[MotionVideo] template re-render for comparison failed: %s', e)
        return False
    return _normalise_for_compare(html) == _normalise_for_compare(rebuilt)


def on_screen_capacity(width: int = 1080, height: int = 1440,
                       font_px: int = MIN_FONT_PX) -> int:
    """Max caption characters that fit the headline box at ``font_px``."""
    return int(_rust_call('motion_template_on_screen_capacity', {
        'width': int(width),
        'height': int(height),
        'font_px': int(font_px),
    }))


def fit_font_px(text: str, width: int = 1080, height: int = 1440) -> int:
    """Largest step whose capacity holds ``text``; :data:`MIN_FONT_PX` if none."""
    return int(_rust_call('motion_template_fit_font_px', {
        'text': text or '',
        'width': int(width),
        'height': int(height),
    }))


def scene_on_screen(scene: dict) -> str:
    """The caption to draw: ``on_screen``, falling back to ``text``."""
    return str(_rust_call('motion_template_scene_on_screen', {
        'scene': scene if isinstance(scene, dict) else {},
    }))


def render_scene_html(scene: dict, *, width: int = 1080, height: int = 1440,
                      duration: float | None = None,
                      scene_index: int = 1, total_scenes: int = 1,
                      theme=None) -> str:
    """Render one scene dict into a composition HTML."""
    return str(_rust_call('motion_template_render_scene_html', {
        'scene': scene if isinstance(scene, dict) else {},
        'width': int(width),
        'height': int(height),
        'duration': float(duration) if duration is not None else None,
        'scene_index': int(scene_index),
        'total_scenes': int(total_scenes),
        'theme_colors': _theme_colors(theme),
    }))
