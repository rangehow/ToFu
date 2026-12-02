"""Server-side execution profiles that narrow a task below its owner's account.

Single-path Rust implementation backed by `tofu-tasks-core::policy_and_modes`.
"""
from __future__ import annotations

from typing import Any

from lib.tasks_pkg import _core_rust_bridge as _bridge

THIRD_PARTY_TEXT = 'third_party_text'
EXECUTION_PROFILES = frozenset({THIRD_PARTY_TEXT})
THIRD_PARTY_CONTEXT_BLOCKS = frozenset({'platform_static', 'current_date'})

_TASK_FIELD = '_executionProfile'
_PASSTHROUGH_CONFIG = ('model', 'stream')


def validate_execution_profile(profile: Any) -> str | None:
    return _bridge.call(
        'policy_and_modes.validate_execution_profile',
        {'profile': profile},
        sanitize=True,
    )


def restricted_task_config(config: dict) -> dict:
    """The complete config of a third-party task, rebuilt rather than merged."""
    from lib.agent_core.personal_scope import apply_headless_personal_defaults
    subset = {key: config[key] for key in _PASSTHROUGH_CONFIG if key in config}
    restricted = _bridge.call(
        'policy_and_modes.restricted_task_config_base',
        {'config': subset},
        sanitize=True,
    )
    return apply_headless_personal_defaults(restricted)


def mark_task(task: dict, profile: str | None) -> None:
    if profile is not None:
        task[_TASK_FIELD] = validate_execution_profile(profile)


def is_third_party_text(task: Any) -> bool:
    return isinstance(task, dict) and task.get(_TASK_FIELD) == THIRD_PARTY_TEXT


__all__ = ['EXECUTION_PROFILES', 'THIRD_PARTY_CONTEXT_BLOCKS', 'THIRD_PARTY_TEXT',
           'is_third_party_text', 'mark_task', 'restricted_task_config',
           'validate_execution_profile']
