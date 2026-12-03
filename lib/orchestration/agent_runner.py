"""Graph scheduling/presentation policy over the ordinary invocation owner (Rust-backed)."""

from __future__ import annotations

from collections.abc import Callable
from contextlib import contextmanager, nullcontext
from copy import deepcopy
from dataclasses import dataclass, field, replace
import threading
from typing import Any

from lib.log import get_logger
from lib.orchestration._execution_projection import render_role_brief
from lib.orchestration._runtime_params import resolve_node_runtime_param
from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.runner_result import OrchestrationAgentResult, OrchestrationModelRoute
from lib.orchestration.tool_usage import OrchestrationToolUsage

logger = get_logger(__name__)

_CHILD_SLIM_KEYS = (
    'id', 'content', 'thinking', 'segments', 'toolRounds', 'finishReason',
    'streamState', 'error', 'model', 'modifiedFiles', 'modifiedFileList',
    'usage', 'apiRounds', 'compactionUsage', 'compactionRoundDetailTruncated',
    'cost', 'usageAccounting',
)


@dataclass(frozen=True)
class OrchestrationAgentRunnerConfig:
    parent_task: dict | None = None
    all_tools: list = field(default_factory=list)
    model: str = ''
    project_path: str = ''
    system_prompt_base: str = ''
    thinking_enabled: bool | None = None
    model_routing_policy: str = 'role_tier'
    worker_context_policy: str = 'handoff'

    def __post_init__(self) -> None:
        _rust_call('runner.validate_config', {
            'worker_context_policy': self.worker_context_policy,
            'model_routing_policy': self.model_routing_policy,
            'model': self.model,
        })

    def executor_options(self) -> dict[str, Any]:
        return {
            'parent_task': self.parent_task, 'all_tools': self.all_tools,
            'model': self.model, 'project_path': self.project_path,
            'system_prompt_base': self.system_prompt_base,
            'thinking_enabled': self.thinking_enabled,
            'model_routing_policy': self.model_routing_policy,
            'worker_context_policy': self.worker_context_policy,
        }


@dataclass(frozen=True)
class PreparedOrchestrationInvocation:
    child: dict
    run: Callable[..., OrchestrationAgentResult]
    prepare_completion: Callable[..., dict | None]


class OrchestrationInvocationRunner:
    """Blocking graph leaf using the same preparation-to-settlement as chat."""

    def __init__(
        self, config: OrchestrationAgentRunnerConfig, *,
        emit: Callable[[dict], None], abort_check: Callable[[], bool],
        model_resolver: Callable[..., str] | None = None,
    ):
        self._config, self._emit, self._abort_check = config, emit, abort_check
        from lib.goal_runs.worker_context import GoalWorkerContext
        from lib.tasks_pkg.invocation_cancellation import ChildCancellationScope
        self._child_cancellation = ChildCancellationScope(
            abort_check, source_signal=(config.parent_task or {}).get('abort_event'),
        )
        self._model_resolver = model_resolver
        self._worker_context = GoalWorkerContext()

    def clear_worker_context(self) -> None:
        self._worker_context.clear()

    def snapshot_worker_context(self) -> dict:
        return self._worker_context.snapshot()

    def restore_worker_context(self, snapshot: dict) -> None:
        self._worker_context.restore(snapshot)

    def _resolve_model_route(self, node: dict) -> OrchestrationModelRoute:
        _ = resolve_node_runtime_param(node, 'tier')
        parent_task = self._config.parent_task or {}
        parent_config = parent_task.get('config') or {}
        owner_user_id = tenant_id = native_provider_id = native_tenant_id = None
        if parent_task.get('_userId') is not None:
            from lib.model_routing.domain import NativeModelSelection
            from lib.tasks_pkg.manager import task_user_id
            owner_user_id = task_user_id(parent_task)
            tenant_id = parent_task.get('_tenant_id')
            native_selection = parent_task.get('_model_routing_selection')
            if isinstance(native_selection, NativeModelSelection):
                from lib.identity import PrincipalContext
                native_provider_id = native_selection.preferred_provider_id or (
                    native_selection.provider_offering.provider_id if native_selection.provider_offering else ''
                )
                native_tenant_id = PrincipalContext.from_payload(parent_task['_principalContext']).tenant_id
        plan = _rust_call('runner.plan_model_route', {
            'node': node, 'selected_model': str(self._config.model or ''),
            'routing_policy': self._config.model_routing_policy,
            'pinned_provider_id': str(parent_config.get('_pinned_provider_id') or ''),
            'owner_user_id': owner_user_id, 'tenant_id': tenant_id,
            'native_provider_id': native_provider_id, 'native_tenant_id': native_tenant_id,
        })
        if plan['resolved']:
            return OrchestrationModelRoute(**plan['route'])
        resolver = self._model_resolver
        if resolver is None:
            from lib.swarm.registry import resolve_model_for_tier
            resolver = resolve_model_for_tier
        selected = plan['selected_model']
        resolved_model = str(resolver(plan['tier'], selected, **plan['resolver_kwargs']) or selected)
        return OrchestrationModelRoute(
            selected_model=selected, resolved_model=resolved_model,
            role=plan['role'], tier=plan['tier'], kind='role_tier',
        )

    def __call__(self, node: dict, context: str, iteration: int, *, before_dispatch=None):
        with self.prepare(node, context, iteration, durable_admission=before_dispatch is not None) as prepared:
            return prepared.run(before_dispatch=before_dispatch)

    @contextmanager
    def prepare(self, node: dict, context: str, iteration: int, *, durable_admission=False, transfer_context=False):
        from lib.goal_runs.worker_context import is_conversation_worker
        from lib.swarm.registry import get_role_system_suffix, scope_tools_for_role
        from lib.swarm.routing import read_only_swarm_tools
        from lib.tasks_pkg.child_invocation import (
            close_unstarted_child_invocation, create_child_invocation, run_child_invocation,
        )
        from lib.tasks_pkg.manager import task_user_id
        from lib.tools.contracts import tool_schema_name

        parent = self._config.parent_task or {}
        original_context = self.snapshot_worker_context() if transfer_context else None
        transfer_config = replace(self._config, all_tools=deepcopy(self._config.all_tools)) if transfer_context else None
        execution_owner, runtime_abort, child = self, node.get('_runtimeAbortCheck'), None
        task_user_id(parent)
        if not parent.get('id'):
            raise ValueError('Graph invocation requires a parent task')
        model_route = self._resolve_model_route(node)
        node_id, role = node.get('id'), node.get('role', 'general')
        emits = resolve_node_runtime_param(node, 'emits')
        conversation_worker = is_conversation_worker(node, self._config.worker_context_policy)
        visible_output = True

        def event_sink(event: dict) -> None:
            from lib.agent_core.publication import check_publication
            check_publication()
            if not visible_output:
                return
            for out_ev in _rust_call('runner.project_child_event', {
                'event': event, 'node_id': node_id, 'role': role,
                'emits': emits, 'model_route': model_route.to_projection(),
            }):
                execution_owner._emit(out_ev)

        tools = (
            [t for t in self._config.all_tools if tool_schema_name(t) != 'ask_human']
            if conversation_worker else scope_tools_for_role(role, self._config.all_tools)
        )
        if not conversation_worker and str(((parent.get('config') or {}).get('_toolOrchestration') or {}).get('multiAgent') or '').lower() == 'read_only':
            tools = read_only_swarm_tools(parent, tools)
        allowed = _rust_call('runner.validate_allowed_tools', {'node': node})
        if allowed is not None:
            allowed_names = frozenset(allowed)
            tools = [t for t in tools if tool_schema_name(t) in allowed_names]
        if model_route.switched:
            self._emit(_rust_call('runner.model_switched_event', {
                'node_id': node_id, 'role': role, 'emits': emits,
                'selected_model': model_route.selected_model, 'resolved_model': model_route.resolved_model,
                'route_role': model_route.role, 'route_tier': model_route.tier,
                'model_route': model_route.to_projection(),
            }))
        if durable_admission:
            from lib.tasks_pkg.invocation_registration import storage_free_parent
            if not storage_free_parent(parent):
                from lib.agent_core.execution_budget import _ensure_execution_budget
                _ensure_execution_budget(parent)
        child = create_child_invocation(
            parent, model=model_route.resolved_model, tools=tools,
            objective=render_role_brief(node) or node.get('name') or 'Execute this step.',
            context=context, role_policy=get_role_system_suffix(role),
            conversation_messages=(self._worker_context.prepare(parent, directive=context) if conversation_worker else None),
            system_prompt=self._config.system_prompt_base, project_path=self._config.project_path,
            thinking_enabled=self._config.thinking_enabled, event_sink=event_sink,
            abort_check=self._child_cancellation,
        )
        entered = closed = executing = False
        execution_thread = completion_writer = None
        preparation_lock = threading.Condition()

        def prepare_completion(event):
            nonlocal completion_writer
            from lib.tasks_pkg.invocation_registration import registered_invocation_id
            with preparation_lock:
                if entered or closed or not durable_admission or completion_writer is not None:
                    raise ValueError('Prepared child cannot reserve another completion binding')
                if registered_invocation_id(child) is None:
                    return None
                from lib.orchestration.invocation_recovery import RegisteredInvocationCompletion
                completion_writer = RegisteredInvocationCompletion(child)
                return completion_writer.prepare(event)

        def execute(*, before_dispatch=None, recipient_runner=None, runtime_abort_check=None):
            nonlocal entered, executing, execution_thread, execution_owner, runtime_abort, visible_output
            with preparation_lock:
                if entered or closed or (durable_admission and not callable(before_dispatch)):
                    raise ValueError('Prepared graph child is closed, consumed or lacks durable admission')
                if recipient_runner is not None and recipient_runner is not self:
                    if (not transfer_context or not isinstance(recipient_runner, OrchestrationInvocationRunner)
                            or recipient_runner._config.parent_task is not parent
                            or recipient_runner._config != transfer_config
                            or recipient_runner.snapshot_worker_context() != original_context):
                        raise ValueError('Prepared graph child context or execution owner changed')
                    execution_owner, runtime_abort = recipient_runner, runtime_abort_check
                if callable(runtime_abort):
                    from lib.tasks_pkg.invocation_cancellation import ChildCancellationScope
                    child['_invocationAbortCheck'] = ChildCancellationScope(
                        lambda: execution_owner._abort_check() or runtime_abort(),
                    )
                else:
                    child['_invocationAbortCheck'] = execution_owner._child_cancellation
                entered = executing = True
                execution_thread = threading.get_ident()
            from lib.tasks_pkg.explained_wait import child_invocation_wait
            bind_output = parent.get('_flowLiveOutputPort')
            try:
                with (bind_output(child) if callable(bind_output) else nullcontext(True)) as visible_output:
                    if before_dispatch is None:
                        with child_invocation_wait(parent, child):
                            run_child_invocation(child)
                    else:
                        def admit_registered_child():
                            from lib.tasks_pkg.invocation_registration import registered_invocation_id
                            invocation_id = registered_invocation_id(child)
                            if invocation_id is None:
                                before_dispatch()
                            else:
                                from lib.orchestration.invocation_recovery import RegisteredInvocationCompletion
                                before_dispatch(
                                    invocation_id=invocation_id,
                                    completion=completion_writer or RegisteredInvocationCompletion(child),
                                )
                        with child_invocation_wait(parent, child):
                            run_child_invocation(child, before_dispatch=admit_registered_child)
                return execution_owner._complete_invocation(
                    child, conversation_worker=conversation_worker, role=role, model_route=model_route,
                )
            finally:
                with preparation_lock:
                    executing = False
                    preparation_lock.notify_all()

        try:
            child['_flow_iteration'], child['_flow_phase'] = iteration, role
            if conversation_worker:
                self._worker_context.hydrate(
                    child, objective=render_role_brief(node),
                    goal_objective=str(parent.get('_goalObjective') or ''),
                )
            yield PreparedOrchestrationInvocation(child, execute, prepare_completion)
        finally:
            import sys
            primary, interrupted = sys.exception(), None
            with preparation_lock:
                closed = True
                if executing and execution_thread == threading.get_ident():
                    raise RuntimeError('Prepared child cannot close its own active scope')
                if executing:
                    child['abort_event'].set()
                while executing:
                    try:
                        preparation_lock.wait()
                    except BaseException as error:
                        interrupted = interrupted or error
                unused = not entered
            if interrupted is not None:
                if primary is None:
                    raise interrupted
                primary.add_note('Prepared child close was interrupted; its invocation still joined')
            if unused:
                try:
                    close_unstarted_child_invocation(child, reason='Prepared graph child was not dispatched')
                except BaseException as error:
                    if primary is None:
                        raise
                    primary.add_note('Unstarted graph child cleanup failed: ' + type(error).__name__)

    def _complete_invocation(self, child, *, conversation_worker, role, model_route):
        from lib.turn_verdict import derive_task_verdict
        parent = self._config.parent_task or {}
        verdict = derive_task_verdict(child)
        if conversation_worker and (child.get('_messages_include_current_run') or verdict.status.value == 'completed'):
            self._worker_context.accept(child)
            if parent.get('convId') and parent.get('_attemptId'):
                parent['_goalWorkerCheckpoint'] = self._worker_context.snapshot()
        elif role == 'virtual_user' and verdict.status.value == 'completed':
            self._worker_context.review(child.get('content') or '')
        slim = {k: child[k] for k in _CHILD_SLIM_KEYS if k in child}
        proj = _rust_call('runner.project_completed_child', {
            'child': slim, 'verdict_status': verdict.status.value,
        })
        usage = proj['tool_usage']
        return OrchestrationAgentResult(
            output=proj['output'], status=proj['status'], error=proj['error'],
            thinking=proj['thinking'], model_route=model_route,
            tool_usage=OrchestrationToolUsage(
                state_changing_tools=tuple(usage['state_changing_tools']),
                exploratory_tools=tuple(usage['exploratory_tools']),
                reported=bool(usage['reported']),
            ),
            output_projection=proj['output_projection'],
        )


OrchestrationSubAgentRunner = OrchestrationInvocationRunner

__all__ = [
    'OrchestrationAgentRunnerConfig', 'OrchestrationInvocationRunner',
    'OrchestrationSubAgentRunner', 'PreparedOrchestrationInvocation',
]
