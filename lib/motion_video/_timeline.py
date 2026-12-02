"""Renderer-neutral program timeline and transition-handle contract (single-path pure Rust)."""

from __future__ import annotations

from lib.slides._rust_bridge import call as _rust_call

__all__ = [
    'TIMELINE_CONTRACT_VERSION', 'TRANSITION_SPECS',
    'normalise_timeline_contract', 'timeline_contract_errors',
    'transition_plan',
]

TIMELINE_CONTRACT_VERSION = 'motion-timeline-v1'

TRANSITION_SPECS: dict[str, dict] = {
    'cold-open': {'overlap_s': 0.0, 'ffmpeg': ''},
    'cut': {'overlap_s': 0.0, 'ffmpeg': ''},
    'match-cut': {'overlap_s': 0.0, 'ffmpeg': ''},
    'push': {'overlap_s': 0.32, 'ffmpeg': 'slideleft'},
    'wipe': {'overlap_s': 0.28, 'ffmpeg': 'wipeleft'},
    'dissolve': {'overlap_s': 0.40, 'ffmpeg': 'fade'},
}


def normalise_timeline_contract(
        scenes: list[dict], *, durations: dict[str, float] | None = None,
        fps: float = 30.0) -> dict:
    """Attach program-time and render-handle metadata to ``scenes`` in place."""
    if not isinstance(scenes, list) or not scenes:
        return {'version': TIMELINE_CONTRACT_VERSION, 'duration_s': 0.0,
                'fps': float(fps), 'transitions': []}
    res = _rust_call('motion_timeline_normalise', {
        'scenes': scenes,
        'durations': durations,
        'fps': float(fps),
    }, sanitize=True)
    for orig, updated in zip(scenes, res.get('scenes') or []):
        if isinstance(orig, dict) and isinstance(updated, dict):
            orig.clear()
            orig.update(updated)
    return dict(res['summary'])


def transition_plan(scenes: list[dict]) -> list[dict]:
    """Return the ordered N-1 transition plan consumed by assembly."""
    return list(_rust_call(
        'motion_timeline_transition_plan',
        {'scenes': list(scenes or [])},
        sanitize=True,
    ))


def timeline_contract_errors(scenes: list[dict]) -> list[str]:
    """Validate the persisted program/render relationship."""
    return list(_rust_call(
        'motion_timeline_errors',
        {'scenes': scenes},
        sanitize=True,
    ))
