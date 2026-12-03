"""Deterministic task-start presentation using frozen producer evidence only (Rust-backed)."""

from lib.billing import _rust_bridge
from .conditions import check_json_bounds
from .errors import AutomationError


def show_task_start_time(arguments: dict, event: dict) -> dict:
    check_json_bounds(arguments)
    if isinstance(event, dict) and event.get('kind') == 'task.started':
        check_json_bounds(event)
    try:
        return _rust_bridge.call(
            'auto_show_task_start_time',
            {'arguments': arguments, 'event': event},
            strict=True,
        )
    except AutomationError:
        raise
    except (TypeError, ValueError) as exc:
        raise AutomationError('invalid_task_start_evidence', 'Task start time differs from frozen producer evidence') from exc
