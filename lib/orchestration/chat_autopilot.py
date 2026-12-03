"""Autopilot-specific completion port for Flow-backed chat runs (Rust-backed)."""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass
from typing import Any

from lib.log import get_logger, task_log_tag
from lib.orchestration._rust_bridge import call as _rust_call

logger = get_logger(__name__)


@dataclass(frozen=True)
class OrchestrationAutopilotCompletionPorts:
    complete_goal_run: Callable[..., dict]
    emit_concluded: Callable[..., None]
    clear_marker: Callable[[dict, str], None]
    clear_run_id: Callable[[dict, str], None]

    @classmethod
    def defaults(cls) -> 'OrchestrationAutopilotCompletionPorts':
        from lib.goal_runs.closeout import emit_run_concluded_event
        from lib.goal_runs.run_pins import clear_run_id
        from lib.goal_runs.service import GoalRunService
        from lib.message_queue import clear_autopilot_marker
        from lib.tasks_pkg.manager._registry import task_user_id
        return cls(
            complete_goal_run=lambda task, terminal: GoalRunService().complete(task, terminal),
            emit_concluded=emit_run_concluded_event,
            clear_marker=lambda task, cid: clear_autopilot_marker(cid, user_id=task_user_id(task)),
            clear_run_id=lambda task, cid: clear_run_id(cid, user_id=task_user_id(task)),
        )


@dataclass(frozen=True)
class OrchestrationAutopilotCompletionResult:
    reason: str
    goal_transitioned: bool
    concluded_emitted: bool
    marker_cleared: bool
    run_id_cleared: bool

    @property
    def ok(self) -> bool:
        return self.goal_transitioned and self.concluded_emitted and self.marker_cleared and self.run_id_cleared


def complete_orchestration_autopilot_flow(
    task: dict, terminal: Any, *, ports: OrchestrationAutopilotCompletionPorts | None = None,
) -> OrchestrationAutopilotCompletionResult:
    ports = ports or OrchestrationAutopilotCompletionPorts.defaults()
    task_id, conversation_id = str(task.get('id') or ''), str(task.get('convId') or '')
    task_tag = task_log_tag(task_id)
    run = ports.complete_goal_run(task, terminal)
    report, full_report = str(task.get('_goalStopReport') or ''), str(task.get('_goalStopReportFull') or '')
    plan = _rust_call('chat.autopilot_closeout_plan', {
        'task_id': task_id, 'task_goal_run_id': str(task.get('_goalRunId') or ''),
        'run_id_from_result': str(run.get('runId') or '') if isinstance(run, dict) else '',
        'category': str(terminal.category or ''), 'stop_reason': str(terminal.stop_reason or ''),
        'report': report, 'full_report': full_report,
    })
    reason, goal_run_id = plan['reason'], plan['goal_run_id']
    results = []
    for label, fn in (
        ('run conclusion', lambda: ports.emit_concluded(task, conversation_id, goal_run_id, reason=reason, report=report, has_full_report=plan['has_full_report'])),
        ('marker cleanup', lambda: ports.clear_marker(task, conversation_id)),
        ('run-id cleanup', lambda: ports.clear_run_id(task, conversation_id)),
    ):
        try:
            fn()
            results.append(True)
        except Exception as exc:
            logger.warning('[FlowChat] autopilot %s failed (non-fatal) task=%s: %s', label, task_tag, exc)
            results.append(False)
    return OrchestrationAutopilotCompletionResult(
        reason=reason, goal_transitioned=True,
        concluded_emitted=results[0], marker_cleared=results[1], run_id_cleared=results[2],
    )


__all__ = [
    'OrchestrationAutopilotCompletionPorts',
    'OrchestrationAutopilotCompletionResult',
    'complete_orchestration_autopilot_flow',
]
