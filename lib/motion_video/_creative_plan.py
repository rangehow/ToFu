"""Deterministic creative packets shared by every motion-video entry point (single-path pure Rust)."""

from __future__ import annotations

from lib.log import get_logger
from lib.slides._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = [
    'NARRATIVE_ROLES', 'normalise_scene_plan',
    'normalise_film_plan', 'frame_packet',
]

NARRATIVE_ROLES = (
    'hook', 'problem', 'mechanism', 'evidence', 'comparison', 'implication',
    'cta', 'credits',
)


def normalise_scene_plan(scene: dict, index: int, total: int, *,
                         previous_blueprint: str = '',
                         previous_motion_family: str = '') -> dict:
    """Fill/repair the creative-plan fields of ``scene`` in place."""
    updated = _rust_call('motion_creative_plan_normalise_scene', {
        'scene': scene or {},
        'index': int(index),
        'total': int(total),
        'previous_blueprint': str(previous_blueprint or ''),
        'previous_motion_family': str(previous_motion_family or ''),
    }, sanitize=True)
    scene.clear()
    scene.update(updated)
    return scene


def normalise_film_plan(scenes: list[dict]) -> list[dict]:
    """Apply the contract to a whole storyboard with adjacent-scene context."""
    updated = _rust_call('motion_creative_plan_normalise_film', {
        'scenes': list(scenes or []),
    }, sanitize=True)
    for orig, new_sc in zip(scenes, updated):
        if isinstance(orig, dict) and isinstance(new_sc, dict):
            orig.clear()
            orig.update(new_sc)
    return scenes


def frame_packet(scene: dict, *, include_reference: bool = True) -> str:
    """Return the mandatory creative packet injected into scene authoring."""
    blueprint = str(scene.get('shot_recipe') or scene.get('blueprint') or '')
    reference_body = None
    if include_reference and blueprint:
        try:
            from lib.motion_video._craft import craft_reference
            body = craft_reference(blueprint)
        except Exception as e:
            logger.debug('[MotionCreativePlan] craft reference unavailable for '
                         '%s: %s', blueprint, e)
            body = ''
        if body:
            reference_body = body
    return str(_rust_call('motion_creative_plan_frame_packet', {
        'scene': scene or {},
        'reference_body': reference_body,
    }, sanitize=True))
