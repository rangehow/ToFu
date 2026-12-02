"""lib/motion_video/_storyboard.py — Zero-LLM storyboard fallback (single-path pure Rust)."""

from __future__ import annotations

from lib.log import get_logger
from lib.slides._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ['build_storyboard']

_DEFAULT_MIN = 2.0
_DEFAULT_TARGET = 6.0
_DEFAULT_MAX = 12.0


def build_storyboard(entries, *, min_scene: float = _DEFAULT_MIN,
                     target_scene: float = _DEFAULT_TARGET,
                     max_scene: float = _DEFAULT_MAX) -> list[dict]:
    """Greedily segment SRT entries into scenes via pure Rust."""
    if not entries:
        return []
    payload_entries = [
        {'index': e.get('index', i + 1) if isinstance(e, dict) else getattr(e, 'index', i + 1),
         'start': float(e['start'] if isinstance(e, dict) else e.start),
         'end': float(e['end'] if isinstance(e, dict) else e.end),
         'text': str((e.get('text') or '') if isinstance(e, dict) else (e.text or ''))}
        for i, e in enumerate(entries)
    ]
    scenes = list(_rust_call('motion_storyboard_build', {
        'entries': payload_entries,
        'min_scene': float(min_scene),
        'target_scene': float(target_scene),
        'max_scene': float(max_scene),
    }))
    if scenes:
        logger.info('[MotionVideo] zero-LLM storyboard: %d cue(s) → %d scene(s), '
                    'span %.2fs', len(entries), len(scenes),
                    scenes[-1]['end'] - scenes[0]['start'])
    return scenes
