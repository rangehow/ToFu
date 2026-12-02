"""Authoritative objective extraction for GoalRun launches (pure-Rust backed)."""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib.billing import _rust_bridge


def projection_text(value: Any) -> str:
    return str(
        _rust_bridge.call(
            'goal_projection_text', {'value': value}, sanitize=True, strict=False,
        )
    )


def is_real_human_projection(message: Any) -> bool:
    if not isinstance(message, Mapping):
        return False
    return bool(
        _rust_bridge.call(
            'goal_is_real_human_projection',
            {'message': dict(message)},
            sanitize=True,
            strict=False,
        )
    )


def objective_from_task(task: Mapping[str, Any]) -> str:
    if not isinstance(task, Mapping):
        return ''
    return str(
        _rust_bridge.call(
            'goal_objective_from_task',
            {'task': {'config': task.get('config'), 'messages': task.get('messages')}},
            sanitize=True,
            strict=False,
        )
    )


__all__ = ['is_real_human_projection', 'objective_from_task', 'projection_text']
