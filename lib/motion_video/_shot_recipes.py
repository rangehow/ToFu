"""Structured shot recipes for the motion-video IR (single-path pure Rust)."""

from __future__ import annotations

from collections.abc import Mapping

from lib.slides._rust_bridge import call as _rust_call

__all__ = [
    'SHOT_CONTRACT_VERSION', 'SHOT_RECIPES', 'choose_shot_recipe',
    'normalise_shot_contract', 'shot_contract_errors',
    'shot_plan_findings', 'shot_recipe_catalog',
]

SHOT_CONTRACT_VERSION = 'motion-shot-v1'
DEFAULT_QA_PROGRESSES = (0.08, 0.5, 0.78, 0.94)


class _ShotRecipeRegistry(Mapping):
    """Read-only view backed lazily by the pure-Rust shot recipe catalog."""

    def _data(self) -> dict[str, dict]:
        return {
            item['id']: {
                'role': item['role'],
                'craft_role': item['craft_role'],
                'motion_family': item['motion_family'],
                'energy': int(item['energy']),
                'duration_s': tuple(float(v) for v in item['duration_s']),
                'phases': int(item['phases']),
                'qa_progresses': tuple(float(v) for v in item['qa_progresses']),
                'hold_s': float(item['hold_s']),
                'rule': item['rule'],
                'constraints': tuple(item['constraints']),
            }
            for item in shot_recipe_catalog()
        }

    def __getitem__(self, key: str) -> dict:
        return self._data()[key]

    def __iter__(self):
        return iter(self._data())

    def __len__(self) -> int:
        return len(self._data())


SHOT_RECIPES: Mapping[str, dict] = _ShotRecipeRegistry()


def choose_shot_recipe(scene: dict, role: str, *, index: int = 1,
                       previous_recipe: str = '',
                       previous_family: str = '') -> str:
    """Choose a resolvable recipe using semantics and film-level diversity."""
    return str(_rust_call('motion_shot_choose_recipe', {
        'scene': scene or {},
        'role': str(role or ''),
        'index': int(index),
        'previous_recipe': str(previous_recipe or ''),
        'previous_family': str(previous_family or ''),
    }, sanitize=True))


def normalise_shot_contract(scene: dict, role: str, *, index: int = 1,
                            previous_recipe: str = '',
                            previous_family: str = '') -> dict:
    """Attach the complete shot contract to one scene in place."""
    updated = _rust_call('motion_shot_normalise_contract', {
        'scene': scene or {},
        'role': str(role or ''),
        'index': int(index),
        'previous_recipe': str(previous_recipe or ''),
        'previous_family': str(previous_family or ''),
    }, sanitize=True)
    scene.clear()
    scene.update(updated)
    return scene


def shot_contract_errors(scenes) -> list[str]:
    """Return structural errors in the normalized shot-plan IR."""
    return list(_rust_call(
        'motion_shot_contract_errors', {'scenes': scenes}, sanitize=True))


def shot_plan_findings(scenes) -> list[dict]:
    """Return advisory film-level findings after structural normalization."""
    return list(_rust_call(
        'motion_shot_plan_findings',
        {'scenes': list(scenes or [])},
        sanitize=True,
    ))


def shot_recipe_catalog() -> list[dict]:
    """Return the public, renderer-neutral recipe catalog."""
    return list(_rust_call('motion_shot_recipe_catalog'))
