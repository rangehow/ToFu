"""Chat flows via FlowExecutor — convergence point for goal mode and Studio flows."""

from __future__ import annotations

from lib.goal_runs.contract import goal_iteration_budget
from lib.orchestration.chat_failure import (
    finalize_orchestration_chat_flow_exception,
    finalize_unavailable_orchestration_chat_flow,
)
from lib.orchestration.chat_flow_runtime import execute_orchestration_chat_flow_task
from lib.orchestration.chat_flow_selection import (
    CHAT_FLOW_ENTRY_AUTOPILOT,
    CHAT_FLOW_ENTRY_SELECTED,
    resolve_chat_flow_definition as _resolve_chat_flow_definition,
    select_chat_flow_entry,
)
from lib.orchestration.chat_launch import (
    build_flow_initial_context,
    build_tools_for_chat_task,
    extract_system_prompt,
    extract_user_request,
)
from lib.orchestration.loop_policy import DEFAULT_EXECUTOR_MAX_ITERATIONS


def _authoring_service():
    from lib.orchestration.authoring_service import OrchestrationAuthoringService
    return OrchestrationAuthoringService()


def _build_builtin(name: str, *, authoring_service=None, **kwargs) -> dict:
    definition = (authoring_service or _authoring_service()).build_builtin(name, **kwargs)
    if definition is None:
        raise ValueError(f'Unknown orchestration builtin {name!r}')
    return definition


def _definition_service(owner_user_id: int, *, tenant_id: str | None = None):
    from lib.orchestration.definition_service import OrchestrationDefinitionService
    return OrchestrationDefinitionService.for_owner(owner_user_id, tenant_id=tenant_id)


def _task_repository_identity(task: dict) -> tuple[int, str | None]:
    from lib.tasks_pkg.manager._registry import task_user_id
    return task_user_id(task), task.get('_tenant_id')


def resolve_chat_flow_definition(
    config: dict, *, definition_service=None,
    owner_user_id: int | None = None, tenant_id: str | None = None,
) -> tuple[dict | None, str]:
    if definition_service is None:
        if not config.get('flowId'):
            from lib.orchestration.definition_resolution import resolve_definition
            resolved = resolve_definition(
                inline=config.get('flowDefinition'),
                builtin=(config.get('flowBuiltin') if isinstance(config.get('flowBuiltin'), str) else ''),
                require_inline_nodes=True,
            )
            return resolved.definition, resolved.source
        if owner_user_id is None:
            raise ValueError('stored chat flow resolution requires owner_user_id')
        definition_service = _definition_service(owner_user_id, tenant_id=tenant_id)
    return _resolve_chat_flow_definition(config, definition_service=definition_service)


def resolve_chat_flow_entry(config: dict):
    kind = select_chat_flow_entry(config)
    if kind == CHAT_FLOW_ENTRY_SELECTED:
        return run_flow_via_chat
    if kind == CHAT_FLOW_ENTRY_AUTOPILOT:
        return run_autopilot_via_flow
    return None


def _extract_user_request(task: dict) -> str:
    return extract_user_request(task)


def _extract_system_prompt(task: dict) -> str:
    return extract_system_prompt(task)


def _build_flow_initial_context(task: dict) -> str:
    return build_flow_initial_context(task)


def _build_tools_for_task(task: dict):
    return build_tools_for_chat_task(task)


def run_autopilot_via_flow(task: dict):
    cfg = task.get('config') or {}
    from lib.goal_runs.recovery import bind_goal_recovery_task
    try:
        seed = bind_goal_recovery_task(task)
    except Exception as error:
        finalize_orchestration_chat_flow_exception(task, error, label='autopilot-recovery')
        return
    if seed is not None:
        return _run_flow_as_chat_task(
            task, seed.definition, label='autopilot-recovery',
            max_iter=seed.metadata['launch']['max_iterations'],
        )
    max_iter = goal_iteration_budget(cfg.get('autopilotMaxIterations'))
    _run_flow_as_chat_task(task, _build_builtin('autopilot', max_iterations=max_iter), label='autopilot', max_iter=max_iter)


def run_flow_via_chat(task: dict):
    cfg = task.get('config') or {}
    owner_user_id, tenant_id = _task_repository_identity(task)
    definitions = _definition_service(owner_user_id, tenant_id=tenant_id)
    defn, source = resolve_chat_flow_definition(cfg, definition_service=definitions)
    if defn is None:
        finalize_unavailable_orchestration_chat_flow(task)
        return
    from lib.orchestration._chat_projection import chat_projection_for_flow
    if chat_projection_for_flow(defn) == 'autopilot':
        max_iter = goal_iteration_budget(cfg.get('flowMaxIterations') or cfg.get('autopilotMaxIterations'))
    else:
        max_iter = int(cfg.get('flowMaxIterations') or DEFAULT_EXECUTOR_MAX_ITERATIONS)
    _run_flow_as_chat_task(task, defn, label=f'flow({source})', max_iter=max_iter, definition_service=definitions)


def _run_flow_as_chat_task(task: dict, defn: dict, *, label: str, max_iter: int,
                           definition_service=None, goal_run_service=None):
    try:
        from lib.orchestration._chat_projection import chat_projection_for_flow
        if chat_projection_for_flow(defn) == 'autopilot':
            if goal_run_service is None:
                from lib.goal_runs.service import GoalRunService
                goal_run_service = GoalRunService()
            goal_run_service.start(task, defn)
        return _execute_flow_as_chat_task(task, defn, label=label, max_iter=max_iter, definition_service=definition_service)
    except Exception as error:
        finalize_orchestration_chat_flow_exception(task, error, label=label)
        return None


def _execute_flow_as_chat_task(task: dict, defn: dict, *, label: str, max_iter: int, definition_service=None):
    if definition_service is None:
        owner_user_id, tenant_id = _task_repository_identity(task)
        definition_service = _definition_service(owner_user_id, tenant_id=tenant_id)
    return execute_orchestration_chat_flow_task(
        task, defn, label=label, max_iterations=max_iter, definition_service=definition_service,
        tool_builder=_build_tools_for_task, context_builder=_build_flow_initial_context,
        system_prompt_builder=_extract_system_prompt,
    )


__all__ = ['run_autopilot_via_flow', 'run_flow_via_chat', 'resolve_chat_flow_definition', 'resolve_chat_flow_entry']
