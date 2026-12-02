"""lib/tasks_pkg/event_invariants.py — Durable task event-log invariants.

Single-path Rust implementation backed by `tofu-tasks-core::delivery_and_events`.
"""

from __future__ import annotations

import os
from dataclasses import dataclass

from lib.log import get_logger, task_log_tag
from lib.tasks_pkg import _core_rust_bridge as _bridge

logger = get_logger(__name__)

__all__ = [
    'InvariantViolation',
    'check_event_log_invariants',
    'maybe_check_task_log',
    'run_task_log_invariants',
]


@dataclass(frozen=True)
class InvariantViolation:
    """One broken invariant: the rule id plus concrete evidence."""

    rule: str
    detail: str


def check_event_log_invariants(
        events, *, allow_open_tail: bool = False
) -> tuple[InvariantViolation, ...]:
    """Fold one ordered event window and return every invariant violation."""
    violations: list[InvariantViolation] = []
    from lib.agent_core.events import EventContractError, assert_registered_event_types
    try:
        assert_registered_event_types(events, consumer='event_invariants')
    except EventContractError as exc:
        violations.append(InvariantViolation('unknown-type', str(exc)))

    rust_rows = _bridge.call(
        'delivery_and_events.check_event_log_invariants',
        {'events': list(events or []), 'allow_open_tail': bool(allow_open_tail)},
        sanitize=True,
    )
    for item in rust_rows:
        violations.append(InvariantViolation(str(item['rule']), str(item['detail'])))
    return tuple(violations)


def run_task_log_invariants(
        task_id: str, *, allow_open_tail: bool = False
) -> tuple[InvariantViolation, ...]:
    """Read one task's durable log and check it."""
    from lib.tasks_pkg.event_log import read_events
    rows = read_events(str(task_id), raise_on_error=True)
    return check_event_log_invariants(rows, allow_open_tail=allow_open_tail)


def maybe_check_task_log(task: dict) -> None:
    """Opt-in terminal-state audit (``TOFU_EVENT_INVARIANTS=1``)."""
    if os.environ.get('TOFU_EVENT_INVARIANTS') != '1':
        return
    task_id = str(task.get('id') or '')
    if not task_id:
        return
    try:
        violations = run_task_log_invariants(
            task_id, allow_open_tail=bool(task.get('aborted')))
    except Exception as exc:
        logger.warning('[event-invariants] audit failed for task=%s: %s',
                       task_log_tag(task_id), exc)
        return
    for violation in violations:
        logger.error('[event-invariants] task=%s %s: %s',
                     task_log_tag(task_id), violation.rule, violation.detail)
