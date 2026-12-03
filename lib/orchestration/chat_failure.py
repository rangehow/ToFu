"""Canonical failure projection for Flow-backed chat tasks (Rust-backed)."""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass

from lib.error_envelope import from_exception, make_envelope
from lib.log import audit_log, get_logger
from lib.orchestration._rust_bridge import call as _rust_call

logger = get_logger(__name__)


@dataclass(frozen=True)
class OrchestrationChatFailurePorts:
    finalize_error: Callable
    fail_goal_run: Callable | None = None

    @classmethod
    def defaults(cls) -> 'OrchestrationChatFailurePorts':
        from lib.goal_runs.service import GoalRunService
        from lib.tasks_pkg.manager import finalize_chat_task_error
        return cls(
            finalize_error=finalize_chat_task_error,
            fail_goal_run=lambda task, reason: GoalRunService().fail(task, reason=reason),
        )


def _settle_started_goal_failure(task: dict, *, reason: str, ports: OrchestrationChatFailurePorts) -> None:
    if not task.get('_goalRunId') or ports.fail_goal_run is None:
        return
    try:
        ports.fail_goal_run(task, reason)
    except Exception as goal_error:
        logger.error('[FlowChat] GoalRun failure settlement failed task=%s: %s', str(task.get('id') or ''), goal_error, exc_info=True)


def unavailable_selected_flow_reference(config: dict) -> str:
    slim = {k: config[k] for k in ('flowId', 'flowBuiltin') if isinstance(config, dict) and k in config}
    return _rust_call('chat.unavailable_ref', {'config': slim})


def finalize_unavailable_orchestration_chat_flow(
    task: dict, *, ports: OrchestrationChatFailurePorts | None = None,
) -> dict:
    ports = ports or OrchestrationChatFailurePorts.defaults()
    config = task.get('config') or {}
    slim = {k: config[k] for k in ('flowId', 'flowBuiltin', 'model') if isinstance(config, dict) and k in config}
    spec = _rust_call('chat.unavailable_failure_spec', {'config': slim})
    selected = spec['selected']
    task['_flow_label'] = spec['flow_label']
    args = dict(spec['envelope_args'])
    error = make_envelope(args.pop('kind'), **args)
    logger.warning('[FlowChat] task=%s selected flow %s unavailable — failing closed', str(task.get('id') or ''), selected)
    audit_log('flow_via_chat_resolution_failed', task_id=task.get('id', ''), flow=selected)
    ports.finalize_error(task, error, flow_reason='definition_unavailable')
    return error


def finalize_orchestration_chat_flow_exception(
    task: dict, error: BaseException, *, label: str, ports: OrchestrationChatFailurePorts | None = None,
) -> dict:
    ports = ports or OrchestrationChatFailurePorts.defaults()
    logger.error('[FlowChat] task=%s label=%s FATAL error', str(task.get('id') or ''), label, exc_info=True)
    audit_log('flow_via_chat_failed', task_id=task.get('id', ''), flow=label, error=type(error).__name__)
    envelope = from_exception(
        error, model=(task.get('config') or {}).get('model', ''),
        context='orchestration-flow-fatal', source='lib.orchestration.chat_flow_runner', kind='internal',
    )
    _settle_started_goal_failure(task, reason='runtime_failure', ports=ports)
    ports.finalize_error(task, envelope, flow_reason='fatal')
    return envelope


__all__ = [
    'OrchestrationChatFailurePorts', 'finalize_orchestration_chat_flow_exception',
    'finalize_unavailable_orchestration_chat_flow', 'unavailable_selected_flow_reference',
]
