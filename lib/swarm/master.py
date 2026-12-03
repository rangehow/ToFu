"""lib/swarm/master.py — Async master orchestrator (Rust-backed planners & projections)."""

from __future__ import annotations

from copy import deepcopy
import logging
import os
import threading
import time
import uuid
from collections.abc import Callable, Iterable

from lib.agent_core.task_runtime import _epoch_ms
from lib.agent_inbox import consume as inbox_consume, enqueue as inbox_enqueue, format_swarm_update
from lib.log import get_logger, log_event
from lib.swarm._rust_bridge import op as _rust_op
from lib.swarm.agent import SubAgent
from lib.swarm.liveness import ProgressBeacon
from lib.swarm.presentation_budget import SWARM_TOOL_TIMELINE_JSON_BYTES, SWARM_TOOL_TIMELINE_ROW_LIMIT
from lib.swarm.protocol import ArtifactStore, SubAgentResult, SubAgentStatus, SubTaskSpec
from lib.swarm.rate_limiter import RateLimiter
from lib.swarm.registry import get_role_model_hint, resolve_model_for_tier
from lib.swarm.resource_policy import swarm_max_parallel, swarm_max_retries
from lib.swarm.scheduler import StreamingScheduler, SwarmExecutorHandoffError
from lib.tools.poll import POLL_WAIT_CAP_S

logger = get_logger(__name__)
_pres_rust = _rust_op("presentation")
_snap_rust = _rust_op("snapshot")
_exec_rust = _rust_op("execution")
_orch_rust = _rust_op("orchestrator")

try:
    _SNAPSHOT_CAS_MIN_INTERVAL_S = float(os.environ.get('TOFU_SWARM_SNAPSHOT_MIN_INTERVAL', '8'))
except (TypeError, ValueError) as e:
    logger.debug('[Swarm] TOFU_SWARM_SNAPSHOT_MIN_INTERVAL parse failed, using default: %s', e)
    _SNAPSHOT_CAS_MIN_INTERVAL_S = 8.0

_RETAINED_EXECUTION_SCHEMA_V1 = 'tofu.retained-assignment-execution/v1'
_RETAINED_EXECUTION_SCHEMA = 'tofu.retained-assignment-execution/v2'
_WAVE_OWNER_LOCK = threading.Lock()
_SNAPSHOT_TOOLCALLS_CAP = SWARM_TOOL_TIMELINE_ROW_LIMIT
_SNAPSHOT_TOOL_TIMELINE_BYTES = SWARM_TOOL_TIMELINE_JSON_BYTES
_TERMINAL_CALLER_STATUSES = frozenset({'done', 'completed', 'failed', 'error', 'cancelled'})


def _copy_execution_context(task: dict) -> dict:
    """Detach borrowed execution policy, excluding publication ownership."""
    from lib.tasks_pkg import workspace_delivery
    copier = getattr(workspace_delivery, 'copy_execution_context', None)
    if copier is not None:
        return deepcopy(copier(task))
    repositories = workspace_delivery.execution_repositories(task)
    if not repositories:
        return {}
    return {
        '_workspaceExecution': {'repositories': [
            {'canonicalRoot': r['canonicalRoot'], 'workspacePath': r['workspacePath']}
            for r in repositories]},
        '_workspaceRootPolicy': deepcopy(workspace_delivery.ensure_execution_roots(task)),
    }


def bind_retained_assignment_context(spec: SubTaskSpec, **kwargs) -> None:
    """Validate retained identity before using the shared assignment boundary."""
    if not spec.retained_agent_id or spec.id != spec.retained_run_id:
        raise ValueError('Retained authority requires a bound assignment')
    bind_assignment_context(spec, **kwargs)


def bind_assignment_context(spec: SubTaskSpec, **kwargs) -> None:
    """Freeze one current-caller grant through the wave preparation boundary."""
    bind_assignment_contexts([spec], **kwargs)


def bind_assignment_contexts(
    specs: list[SubTaskSpec], *, parent_task: dict, parent_config: dict, all_tools: list,
    model: str, project_path: str = '', thinking_enabled: bool | None = None,
    abort_check: Callable | None = None, on_agent_usage: Callable | None = None,
    validate_only: bool = False, wave_owner: bool = False,
) -> dict[str, dict]:
    """Prepare the whole wave before publishing grants; no process-wide cache."""
    chk = _orch_rust(
        "validate_assignment_specs",
        specs=[
            {"id": s.id if isinstance(s.id, str) else None,
             "retained_agent_id": s.retained_agent_id or "",
             "retained_run_id": s.retained_run_id or ""}
            for s in specs
        ],
    )
    if not chk.get("ok"):
        raise ValueError(chk.get("message") or 'Invalid assignment identity')
    templates: dict[str, dict] = {}
    prepared: list[dict] = []

    def _template_for(selected_model: str) -> dict:
        if selected_model not in templates:
            templates[selected_model] = _prepare_assignment_context(
                parent_task=parent_task, parent_config=parent_config, all_tools=all_tools,
                model=selected_model, project_path=project_path, thinking_enabled=thinking_enabled)
        return templates[selected_model]

    if validate_only:
        _template_for(model)
    for spec in specs:
        tmpl = _template_for(spec.model_override or model)
        if not validate_only:
            context = deepcopy(tmpl)
            context['assignment_id'] = spec.id
            prepared.append(context)
    from lib.tasks_pkg.native_parent import native_parent_binding
    native = native_parent_binding(parent_task) if prepared else None
    owner = (_attach_wave_owner(parent_task, [s.id for s in specs])
             if wave_owner and prepared and native is None else None)
    for spec, context in zip(specs, prepared):
        spec.retained_execution_context = context
        spec.retained_assignment_parent = parent_task
        spec.retained_assignment_abort_check = abort_check
        spec.retained_assignment_usage = on_agent_usage
        spec.retained_assignment_native = native
        spec.retained_assignment_owner = owner
    return templates


def _attach_wave_owner(caller: dict, spec_ids: list[str]) -> dict | None:
    """Attach a follow-up wave's admission owner under the still-live caller."""
    budget = caller.get('_executionBudget')
    if budget is None or budget.records_membership():
        return None
    from lib.agent_core.execution_budget import inherit_execution_budget
    owner = {'id': f"{caller['id']}:wave:{uuid.uuid4().hex}", 'status': 'running',
             'config': {}, '_waveSpecIds': set(spec_ids)}
    inherit_execution_budget(caller, owner)
    return owner


def release_assignment_owner(spec: SubTaskSpec) -> None:
    """Drop one spec's claim on its wave owner; the last claim detaches it."""
    owner = spec.retained_assignment_owner
    spec.retained_assignment_owner = None
    if owner is None:
        return
    with _WAVE_OWNER_LOCK:
        owner['_waveSpecIds'].discard(spec.id)
        last = not owner['_waveSpecIds']
    if last:
        from lib.agent_core.execution_budget import close_execution_budget
        close_execution_budget(owner)


def _prepare_assignment_context(
    *, parent_task: dict, parent_config: dict, all_tools: list,
    model: str, project_path: str, thinking_enabled: bool | None,
) -> dict:
    """Snapshot declared authority once, excluding credentials/runtime handles."""
    from lib.identity import PrincipalContext
    from lib.tasks_pkg.child_invocation import inherit_child_config, snapshot_conversation_child_policy
    from lib.tasks_pkg.delegate_mode import delegation_config_view, delegation_policy_view
    from lib.tasks_pkg.native_parent import share_native_parent
    from lib.tasks_pkg.requirement_source import snapshot_requirement_source
    from lib.tasks_pkg.workspace_delivery import ensure_execution_roots
    from lib.tools.contracts import tool_schema_name

    principal = PrincipalContext.from_payload(parent_task['_principalContext'])
    if principal.require_owner(context='retained assignment') != parent_task['_userId']:
        raise PermissionError('Retained assignment owner mismatch')
    source = dict(delegation_policy_view(parent_task))
    source['config'] = {**(source.get('config') or {}),
                        **delegation_config_view(parent_task, parent_config)}
    share_native_parent(parent_task, source)
    tools = deepcopy(all_tools)
    names = [tool_schema_name(tool) for tool in tools]
    selected_names = set(names)
    source['config']['_executableToolCatalog'] = tools
    for carrier in (source, source['config']):
        for key, value in list(carrier.items()):
            if key.endswith('ByName') and isinstance(value, dict):
                carrier[key] = {n: e for n, e in value.items() if n in selected_names}
    policy = snapshot_conversation_child_policy(
        source, model=model, tools=all_tools, project_path=project_path, thinking_enabled=thinking_enabled)
    workspace_source = {**parent_task, 'config': inherit_child_config(parent_task.get('config') or {})}
    execution_context = _copy_execution_context(workspace_source)
    if '_workspaceRootPolicy' not in execution_context:
        execution_context['_workspaceRootPolicy'] = deepcopy(
            ensure_execution_roots(workspace_source) or {'primaryPath': '', 'roots': {}})
    built = _orch_rust(
        "build_assignment_context",
        policy_config=policy['config'],
        conv_tool_policy=policy['conversation_tool_policy'],
        tools=tools,
        tool_names=[str(n or '') for n in names],
        model=model,
        project_path=project_path,
        thinking_enabled=thinking_enabled,
        principal=principal.to_payload(),
        tenant_id=parent_task.get('_tenant_id'),
        execution_context=execution_context,
        parent_task_id=str(parent_task['id']),
        parent_conversation_id=str(parent_task.get('convId') or ''),
        parent_turn_id=str(parent_task.get('_turnId') or ''),
        parent_attempt_id=str(parent_task.get('_attemptId') or ''),
        transient_runtime=bool(parent_task.get('_transientRuntime') or parent_task.get('_invocationStorageFree')),
        requirement_source=snapshot_requirement_source(parent_task),
    )
    if not built.get("ok"):
        raise ValueError(built.get("message") or 'Invalid retained assignment context')
    return built["context"]


def _retained_assignment_proxy(spec: SubTaskSpec, session_parent: dict) -> tuple[dict, dict]:
    """Reconstruct only known frozen authority; missing restart grants deny."""
    from lib.identity import PrincipalContext
    from lib.model_routing import share_request_routing_authority
    from lib.project_dispatch.admission import share_dispatch_root
    from lib.tasks_pkg.requirement_source import restore_requirement_source, snapshot_requirement_source
    from lib.tasks_pkg.worker_binding import share_conversation_worker
    from lib.tools.contracts import tool_schema_name

    context = spec.retained_execution_context
    res = _exec_rust(
        "validate_retained_assignment_context",
        context=context if isinstance(context, dict) else None,
        spec_id=str(spec.id),
        retained_agent_id=str(spec.retained_agent_id or ""),
        retained_run_id=str(spec.retained_run_id or ""),
    )
    if not res.get("ok"):
        raise ValueError(res.get("message") or 'Invalid retained assignment execution authority')
    principal = PrincipalContext.from_payload(context.get('principal') or {})
    owner = principal.require_owner(context='retained assignment recovery')
    decision = (session_parent.get('config') or {}).get('_toolOrchestration') or {}
    built = _orch_rust(
        "build_retained_proxy_parent",
        context=context,
        owner=owner,
        principal_tenant=principal.tenant_id,
        principal_payload=principal.to_payload(),
        session_owner=session_parent['_userId'],
        session_tenant=str(session_parent.get('_tenant_id') or ''),
        session_conv_id=str(session_parent.get('convId', '')),
        session_multi_agent=str(decision.get('multiAgent') or ''),
    )
    if not built.get("ok"):
        raise PermissionError(built.get("message") or 'Retained assignment scope/owner mismatch')
    parent = built["parent"]
    source = context.get('requirement_source')
    if 'requirement_source' not in context:
        source = snapshot_requirement_source({**parent,
            '_turnId': context.get('parent_turn_id'), '_attemptId': context.get('parent_attempt_id')})
    if source is not None:
        restore_requirement_source(parent, source)
    current = spec.retained_assignment_parent
    if current is not None:
        current_principal = PrincipalContext.from_payload(current['_principalContext'])
        if (current_principal.to_payload() != principal.to_payload()
                or current.get('_userId') != owner
                or str(current.get('id')) != context['parent_task_id']
                or str(current.get('_tenant_id') or '') != str(context.get('tenant_id') or '')):
            raise PermissionError('Retained assignment current principal changed')
        from lib.agent_core.execution_budget import share_execution_budget
        from lib.tasks_pkg.native_parent import bind_native_parent
        share_execution_budget(spec.retained_assignment_owner or current, parent)
        bind_native_parent(spec.retained_assignment_native, parent)
        share_conversation_worker(current, parent)
        if '_tool_env' in current:
            parent['_tool_env'] = current['_tool_env']
        documents = current.get('_toolContractDocumentsByName')
        if isinstance(documents, dict):
            names = {tool_schema_name(tool) for tool in context['tools']}
            parent['_toolContractDocumentsByName'] = deepcopy(
                {n: v for n, v in documents.items() if n in names})
    elif session_parent.get('id') == parent['id']:
        share_conversation_worker(session_parent, parent)
    share_dispatch_root(current if current is not None else session_parent, parent)
    share_request_routing_authority(current if current is not None else session_parent, parent)
    return parent, context


def _checkpoint_outcome(checkpoint: dict) -> str:
    return _snap_rust("checkpoint_outcome", checkpoint=checkpoint if isinstance(checkpoint, dict) else {})


def _result_output_fields(result: SubAgentResult, *, answer_key: str) -> dict:
    return _snap_rust(
        "result_output_fields", status=str(result.status or ""),
        error_message=str(result.error_message or ""), final_answer=str(result.final_answer or ""),
        contract_error=str(result.contract_error or ""), answer_key=answer_key,
    )


def _last_assistant_text(messages: list) -> str:
    return _snap_rust("last_assistant_text", messages=list(messages or []))


def _count_file_writes(tool_log: list) -> int:
    return int(_pres_rust("count_file_writes", tool_log=list(tool_log))) if tool_log else 0


def _timeline_json_bytes(tool_calls: list[dict]) -> int:
    return int(_pres_rust("json_bytes", value=tool_calls))


def _bounded_timeline_call(entry: dict, name: str) -> dict:
    return _pres_rust("bounded_timeline_call", entry=entry, name=str(name or ""))


def _fit_timeline_byte_budget(tool_calls: list[dict], omitted: int):
    res = _pres_rust("fit_timeline_byte_budget", calls=list(tool_calls),
                     omitted=int(omitted), budget_bytes=SWARM_TOOL_TIMELINE_JSON_BYTES)
    return res["calls"], int(res["omitted"])


def _snapshot_tool_timeline(tool_log: list):
    if not tool_log:
        return [], [], 0
    res = _pres_rust("snapshot_tool_timeline", tool_log=list(tool_log))
    return res["names"], res["calls"], int(res["omitted"])


def _build_sub_agent(
    spec: SubTaskSpec, *, parent_task: dict, all_tools: list, model: str,
    thinking_enabled: bool | None, on_event: Callable | None, abort_check: Callable | None,
    project_path: str, artifact_store: ArtifactStore | None,
    output_file: str = '', swarm_key: str = '', swarm_run_id: str = '',
) -> SubAgent:
    """Construct a SubAgent without starting execution."""
    logger.info('[Master:Spawn] id=%s role=%s model=%s objective=%.80s deps=%s',
                spec.id, spec.role, model or '(default)', spec.objective, spec.depends_on or [])
    agent = SubAgent(
        spec, parent_task=parent_task, all_tools=all_tools, model=model,
        thinking_enabled=thinking_enabled, on_event=on_event, abort_check=abort_check,
        project_path=project_path, artifact_store=artifact_store,
    )
    if output_file:
        agent.output_file = output_file
    if swarm_key:
        agent.swarm_key = swarm_key
        agent.swarm_run_id = swarm_run_id
    return agent


class MasterOrchestrator:
    """Owns a conversation-scoped swarm spawned by one main task."""

    def __init__(
        self, task_id: str, conv_id: str, specs: list[SubTaskSpec], *, user_id,
        project_path: str = '', model: str = '', thinking_enabled: bool | None = None,
        search_mode: str = 'multi', on_progress: Callable | None = None,
        abort_check: Callable | None = None, all_tools: list | None = None,
        max_parallel: int = 8, max_retries: int = 1, output_dir: str = '',
        parent_config: dict | None = None, parent_task: dict | None = None,
        inbox_key: str = '', on_settled: Callable | None = None,
        on_agent_usage: Callable | None = None,
        before_agent_admission: Callable[[], None] | None = None,
    ):
        self.task_id, self.conv_id, self.user_id = task_id, conv_id, user_id
        parent_turn_id = str((parent_task or {}).get('_turnId') or '')
        self._snapshot_turn_ids: set[str] = {parent_turn_id} if parent_turn_id else set()
        self.on_agent_usage, self.on_settled = on_agent_usage, on_settled
        self.continuation_source = (parent_config or {}).get('_swarmContinuationSource') or task_id
        self.inbox_key = inbox_key or conv_id or task_id
        self.specs = list(specs)
        self.project_path, self.model = project_path, model
        self.thinking_enabled, self.search_mode = thinking_enabled, search_mode
        self.on_progress = on_progress
        self.abort_check = abort_check or (lambda: False)
        from lib.tasks_pkg.invocation_cancellation import ChildCancellationScope
        self._child_cancellation = ChildCancellationScope(lambda: self._aborted or self.abort_check())
        self.before_agent_admission = before_agent_admission
        self.all_tools = all_tools or []
        lim = _orch_rust(
            "normalize_master_limits",
            max_parallel=max_parallel if isinstance(max_parallel, (int, float, str, bool)) else None,
            max_retries=max_retries if isinstance(max_retries, (int, float, str, bool)) else None,
            parallel_ceiling=int(swarm_max_parallel()),
            retry_ceiling=int(swarm_max_retries()),
        )
        self.max_parallel, self.max_retries = int(lim["max_parallel"]), int(lim["max_retries"])
        self.max_total_agents = 0
        self.output_dir = output_dir

        logger.info('[Master:%s] Init — %d specs model=%s parallel=%d retries=%d output_dir=%s',
                    task_id, len(specs), model or '(default)', self.max_parallel, self.max_retries,
                    self.output_dir or '(none)')
        self.artifact_store = ArtifactStore()
        self.rate_limiter = RateLimiter(max_concurrent=self.max_parallel, owner_key=user_id)
        self._checkpoint_writer_epoch = 0
        self._agents: dict[str, SubAgent] = {}
        self._results: list[tuple[SubTaskSpec, SubAgentResult]] = []
        self._results_by_id: dict[str, tuple[SubTaskSpec, SubAgentResult]] = {}
        self._recovered_partial_outputs: dict[str, str] = {}
        self._lock = threading.Lock()
        from lib.swarm.message_receipts import ResidentReceipts
        self.resident_receipts = ResidentReceipts()
        self._aborted = self._restart_suspended = self._stop_stalled = False
        self._last_snapshot_cas = float('-inf')
        self._snapshot_cas_lock = threading.Lock()
        self._completion_event = threading.Event()
        self._delivered_result_ids: set[str] = set()
        self._recorded_result_ids: set[str] = set()

        pt, pc = parent_task or {}, parent_config or {}
        self._parent_task_proxy = {
            'id': pt.get('id') or task_id, 'convId': conv_id, '_userId': user_id,
            '_tenant_id': pt.get('_tenant_id', pc.get('_tenant_id')),
            'config': deepcopy(pc), 'model': pc.get('model') or model,
        }
        if parent_task is not None:
            self._parent_task_proxy.update(_copy_execution_context(parent_task))
        for field in ('_principalContext', '_transientRuntime', '_invocationStorageFree'):
            val = pt.get(field, pc.get(field))
            if val is not None:
                self._parent_task_proxy[field] = val
        for field in ('_tool_env', '_toolContractDocumentsByName'):
            if field in pt:
                self._parent_task_proxy[field] = pt[field]
        for field in ('_principalContext', '_tool_env', '_invocationEventSink', '_executionBudget'):
            self._parent_task_proxy['config'].pop(field, None)
        if parent_task is not None:
            from lib.agent_core.execution_budget import share_execution_budget
            from lib.model_routing import share_request_routing_authority
            from lib.project_dispatch.admission import share_dispatch_root
            from lib.tasks_pkg.native_parent import resolve_native_parent, share_native_parent
            from lib.tasks_pkg.requirement_source import requirement_source
            from lib.tasks_pkg.worker_binding import share_conversation_worker
            share_execution_budget(parent_task, self._parent_task_proxy)
            share_dispatch_root(parent_task, self._parent_task_proxy)
            share_request_routing_authority(parent_task, self._parent_task_proxy)
            budget = self._parent_task_proxy.get('_executionBudget')
            if budget is not None and resolve_native_parent(parent_task)[0] is None:
                self._promote_proxy_to_budget_root(budget, parent_task)
            share_native_parent(parent_task, self._parent_task_proxy)
            share_conversation_worker(parent_task, self._parent_task_proxy)
            source = requirement_source(parent_task)
            if source is not None:
                self._parent_task_proxy['_turnRequirementSource'] = source.validate(self._parent_task_proxy)
        worker = self._parent_task_proxy.get('_conversationWorkerContext')
        if worker is not None:
            caller_abort = self.abort_check
            self.abort_check = lambda: bool(caller_abort() or worker.cancellation_requested)

        self._scheduler: StreamingScheduler | None = None
        self._driver_thread: threading.Thread | None = None
        self._terminated = False
        self._terminated_event = threading.Event()
        self._driver_error: str | None = None
        self._beacon = ProgressBeacon()
        self._stalled_agents: dict[str, dict] = {}
        self._resume_messages: dict[str, list] = {}
        self._resume_rounds: dict[str, int] = {}
        self._resume_results: dict[str, dict] = {}

    def _promote_proxy_to_budget_root(self, budget, parent_task) -> None:
        from lib.agent_core.execution_budget import tokens as _budget_tokens
        proxy = self._parent_task_proxy
        with budget._lock:
            same_id = proxy['id'] == parent_task['id']
            old_root = budget._active.get(budget.root_id)
            proxy['status'] = 'running'
            proxy['aborted'] = False
            proxy['config']['executionLimits'] = dict(budget.limits)
            rid, pid = budget.root_id, proxy['id']
            m_tok = budget._model_tokens.pop(rid, _budget_tokens(parent_task.get('usage')))
            c_calls = budget._control_tool_calls.pop(rid, 0)
            m_ord = budget._actor_model_ordinals.pop(rid, 0)
            t_ord = budget._actor_tool_ordinals.pop(rid, 0)
            if not same_id:
                budget._active.pop(rid, None)
            budget._model_tokens[pid], budget._control_tool_calls[pid] = m_tok, c_calls
            budget._actor_model_ordinals[pid], budget._actor_tool_ordinals[pid] = m_ord, t_ord
            budget._active[pid], budget.root_id = proxy, pid
            proxy['_executionBudgetControlTaskId'] = pid
            if not same_id and old_root is not None and old_root.get('_executionBudget') is budget:
                old_root.pop('_executionBudget', None)

    def _resolve_spec_model(self, spec: SubTaskSpec) -> str:
        agent = self._agents.get(spec.id)
        if agent is not None:
            return getattr(agent, 'model', '')
        parent, model = self._parent_task_proxy, self.model
        if spec.retained_agent_id or spec.retained_execution_context is not None:
            parent, context = _retained_assignment_proxy(spec, self._parent_task_proxy)
            model = context['model']
            if spec.retained_agent_id:
                return model
        if spec.model_override:
            return spec.model_override
        return resolve_model_for_tier(
            get_role_model_hint(spec.role), model, role=spec.role,
            provider_id=parent['config'].get('_pinned_provider_id', ''),
            owner_user_id=self.user_id, tenant_id=parent.get('_tenant_id'),
        )

    def _spec_wire(self, spec: SubTaskSpec) -> dict:
        return {
            "id": spec.id, "role": spec.role, "model": self._resolve_spec_model(spec),
            "objective": spec.objective, "required_for_completion": spec.required_for_completion,
            "depends_on": list(spec.depends_on or []),
        }

    def _live_tool_log(self, agent, *, tail_cap: int | None = None) -> tuple[list, int]:
        ag_res = getattr(agent, 'result', None) if agent else None
        if ag_res is None:
            return [], 0
        lock = getattr(agent, '_tool_log_lock', None)
        raw = ag_res.tool_log or []
        if lock is not None:
            with lock:
                total = len(raw)
                sliced = [dict(e) for e in raw[-tail_cap:]] if tail_cap is not None else list(raw)
        else:
            total = len(raw)
            sliced = [dict(e) for e in raw[-tail_cap:]] if tail_cap is not None else list(raw)
        return sliced, total

    def _make_agent(self, spec: SubTaskSpec) -> SubAgent:
        parent, tools, model = self._parent_task_proxy, self.all_tools, self.model
        project_path, thinking = self.project_path, self.thinking_enabled
        abort = self._child_cancellation
        context = None
        if spec.retained_agent_id or spec.retained_execution_context is not None:
            parent, context = _retained_assignment_proxy(spec, self._parent_task_proxy)
            tools, model = context['tools'], context['model']
            project_path, thinking = context['project_path'], context['thinking_enabled']

            def abort():
                current = spec.retained_assignment_parent or {}
                if spec.retained_assignment_parent is None:
                    return bool(self._aborted or self.abort_check())
                check = spec.retained_assignment_abort_check
                ev = current.get('abort_event')
                caller_stop = (check() if check else (
                    current.get('status') not in _TERMINAL_CALLER_STATUSES and ev and ev.is_set()))
                return bool(self._aborted or current.get('aborted') or caller_stop)

        out_path = os.path.join(self.output_dir, f'{spec.id}.log') if self.output_dir else ''
        agent = _build_sub_agent(
            spec, parent_task=parent, all_tools=tools, model=model, thinking_enabled=thinking,
            on_event=self.on_progress, abort_check=abort, project_path=project_path,
            artifact_store=self.artifact_store, output_file=out_path,
            swarm_key=self.inbox_key, swarm_run_id=self.task_id,
        )
        agent._checkpoint_writer_epoch = getattr(self, '_checkpoint_writer_epoch', 0)
        if context is not None and not context['transient_runtime']:
            from lib.swarm.run_messages import binding_for
            agent._assignment_message_binding = binding_for(
                self._parent_task_proxy, spec, self.inbox_key, run_id=self.task_id)

        resume = self._resume_messages.get(spec.id)
        resume_rounds = max(0, int(self._resume_rounds.get(spec.id, 0) or 0))
        found_value = None
        if spec.retained_agent_id:
            from lib.swarm.retained_repository import RetainedAgentRepository
            repo = RetainedAgentRepository(
                self.user_id, tenant_id=str(self._parent_task_proxy.get('_tenant_id') or ''))
            found = repo.get(spec.retained_scope, spec.retained_agent_id)
            if (found is None or found[0].get('state') != 'busy'
                    or found[0].get('run_id') != spec.retained_run_id):
                raise RuntimeError('Retained agent assignment was superseded')

            def bind_session(val):
                if val.get('state') != 'busy' or val.get('run_id') != spec.retained_run_id:
                    raise RuntimeError('Retained agent assignment was superseded')
                val['run_session_id'], val['run_conversation_id'] = self.task_id, self.conv_id
                return val

            found_value = found[0]
            if (found_value.get('run_session_id') != self.task_id
                    or found_value.get('run_conversation_id') != self.conv_id):
                found_value = repo.change(spec.retained_scope, spec.retained_agent_id, bind_session)
        if resume:
            agent.restore_checkpoint(resume, resume_rounds, self._resume_results.get(spec.id))
        elif spec.retained_agent_id and found_value and found_value.get('messages'):
            prior = found_value['messages']
            content = spec.objective + ('\n\n## Context\n' + spec.context if spec.context else '')
            agent.restore_checkpoint(prior + [{'role': 'user', 'content': content}], 0)
        agent.progress_beacon = self._beacon
        if getattr(self, '_sql_run_identity', None) is not None and self.before_agent_admission is not None:
            agent._recovery_dispatch_guard = self.before_agent_admission
        with self._lock:
            self._agents[spec.id] = agent
        return agent

    @property
    def is_restart_suspended(self) -> bool:
        return getattr(self, '_restart_suspended', False)

    def _build_agent_snapshot(self) -> dict:
        with self._lock:
            results = dict(self._results_by_id)
            started_at = self._scheduler.started_at_map() if self._scheduler else {}
            specs, terminated = list(self.specs), self._terminated
        spec_rows = [self._spec_wire(spec) for spec in specs]
        results_wire, live_wire = {}, {}
        for spec in specs:
            pair = results.get(spec.id)
            if pair is not None:
                _, result = pair
                results_wire[spec.id] = {
                    "status": result.status, "error_message": result.error_message or "",
                    "elapsed_seconds": result.elapsed_seconds, "total_tokens": result.total_tokens or 0,
                    "rounds_used": result.rounds_used, "final_answer": (result.final_answer or ''),
                    "tool_log": list(result.tool_log or []),
                    "resolved_model": getattr(self._agents.get(spec.id), 'model', '') or self._resolve_spec_model(spec),
                }
            else:
                agent = self._agents.get(spec.id)
                ag_res = getattr(agent, 'result', None) if agent is not None else None
                if ag_res is not None:
                    live_log, _ = self._live_tool_log(agent)
                    live_wire[spec.id] = {
                        "tool_log": live_log,
                        "total_tokens": int(getattr(ag_res, 'total_tokens', 0) or 0),
                        "rounds_used": int(getattr(ag_res, 'rounds_used', 0) or 0),
                    }
        snap = _snap_rust(
            "build_agent_snapshot",
            specs=spec_rows, results_by_id=results_wire, live_agents=live_wire,
            started_at_ms={sid: _epoch_ms(ts) for sid, ts in started_at.items()},
            stalled_agents=dict(getattr(self, '_stalled_agents', None) or {}),
            terminated=bool(terminated), restart_suspended=bool(self.is_restart_suspended),
            aborted=bool(getattr(self, '_aborted', False)), task_id=str(self.task_id),
        )
        from lib.swarm.message_receipts import snapshot_receipts
        snap.update(snapshot_receipts(self, snap['agents'], specs))
        return snap

    def persist_message_receipts(self) -> None:
        self._persist_agent_snapshot(force=True)

    def _persist_agent_snapshot(self, *, force: bool = False, cas: bool = True) -> None:
        try:
            snapshot = self._build_agent_snapshot()
            agent_ids = [a['id'] for a in snapshot.get('agents') or []]
            if not agent_ids:
                return
            from lib.swarm import snapshot as _snap
            agent_id_set = set(agent_ids)
            try:
                from lib.tasks_pkg.manager.runtime import chat_task_runtime

                def _stamp_task(task):
                    for rr in task.get('toolRounds') or []:
                        hids = _snap.matching_snapshot_ids(rr, snapshot) & agent_id_set
                        if hids:
                            _snap.stamp_round(rr, _snap.filter_snapshot(snapshot, hids))

                chat_task_runtime.update_matching(
                    predicate=lambda t: t.get('convId') == self.conv_id and int(t.get('_userId') or 0) == int(self.user_id),
                    updater=_stamp_task,
                )
            except Exception as e:
                logger.debug('[Master:%s] live-task snapshot stamp skipped: %s', self.task_id, e)
            if not cas:
                return
            now = time.monotonic()
            with self._snapshot_cas_lock:
                due = force or (now - self._last_snapshot_cas >= _SNAPSHOT_CAS_MIN_INTERVAL_S)
                if due:
                    self._last_snapshot_cas = now
            if not due:
                return
            with self._lock:
                snapshot_turn_ids = tuple(sorted(self._snapshot_turn_ids))
            _snap.persist_snapshot_to_conversation(
                self.conv_id, agent_ids, snapshot, user_id=self.user_id,
                turn_ids=snapshot_turn_ids or None)
        except Exception as e:
            logger.warning('[Master:%s] agent snapshot persist failed: %s', self.task_id, e, exc_info=True)

    def _on_agent_start_callback(self, spec: SubTaskSpec) -> None:
        logger.info('[Master:%s] AGENT_START agent-%s-%s role=%s objective=%.120s',
                    self.task_id, spec.role, spec.id, spec.role, spec.objective)
        self._persist_agent_snapshot(cas=False)
        if self.on_progress:
            self.on_progress(_orch_rust(
                "build_agent_start_event", spec_id=spec.id, role=spec.role,
                objective=spec.objective, model=self._resolve_spec_model(spec),
            ))

    def _on_agent_complete_callback(self, spec: SubTaskSpec, result: SubAgentResult) -> None:
        terminal_status = _orch_rust(
            "normalize_terminal_status", status=str(result.status or ""),
            error_message=str(result.error_message or ""),
        )
        if terminal_status != result.status:
            result.status = terminal_status
        logger.info('[Master:%s] AGENT_COMPLETE agent-%s-%s status=%s elapsed=%.1fs tokens=%d rounds=%d',
                    self.task_id, spec.role, spec.id, terminal_status,
                    result.elapsed_seconds, result.total_tokens, result.rounds_used)
        if not (self._restart_suspended and result.status in ('cancelled', 'interrupted')):
            try:
                if not (self._parent_task_proxy.get('_transientRuntime')
                        or self._parent_task_proxy.get('_invocationStorageFree')):
                    from lib.swarm.run_messages import RunMessageRepository, binding_for
                    RunMessageRepository(
                        binding_for(self._parent_task_proxy, spec, self.inbox_key, run_id=self.task_id),
                        checkpoint_writer_epoch=getattr(self, '_checkpoint_writer_epoch', 0),
                    ).close()
            except Exception:
                logger.warning('[Master:%s] terminal mailbox fence uncertain agent=%s',
                               self.task_id, spec.id, exc_info=True)
        with self._lock:
            if spec.id in self._results_by_id:
                return
            self._results.append((spec, result))
            self._results_by_id[spec.id] = (spec, result)
            self._stalled_agents.pop(spec.id, None)
        if self._restart_suspended and result.status in ('cancelled', 'interrupted'):
            self._completion_event.set()
            return
        usage_rollup = (spec.retained_assignment_usage
                        if spec.retained_agent_id or spec.retained_execution_context is not None
                        else self.on_agent_usage)
        if usage_rollup is not None:
            try:
                usage_rollup({
                    'prompt_tokens': result.prompt_tokens, 'completion_tokens': result.completion_tokens,
                    'total_tokens': result.total_tokens, 'cost_usd': result.cost_usd,
                }, int(result.tool_calls_made or 0))
            except Exception as e:
                logger.warning('[Master:%s] child usage rollup failed for %s: %s', self.task_id, spec.id, e)
        self._record_run_result(spec, result)
        self._publish_completion_inbox(spec, result)
        self._completion_event.set()
        for label, fn in (
            ('completion snapshot', self._persist_agent_snapshot),
            ('completion progress callback', lambda: self._emit_agent_complete(spec, result, terminal_status)),
        ):
            try:
                fn()
            except Exception:
                logger.warning('[Master:%s] %s failed', self.task_id, label, exc_info=True)
        if spec.retained_agent_id or spec.retained_execution_context is not None:
            spec.retained_assignment_parent = spec.retained_assignment_abort_check = None
            spec.retained_assignment_usage = spec.retained_assignment_native = None
            release_assignment_owner(spec)

    def _emit_agent_complete(self, spec: SubTaskSpec, result: SubAgentResult, terminal_status: str) -> None:
        if not self.on_progress:
            return
        model = getattr(self._agents.get(spec.id), 'model', '') or self._resolve_spec_model(spec)
        self.on_progress(_snap_rust(
            "build_agent_complete_event",
            spec={"id": spec.id, "role": spec.role, "objective": spec.objective},
            result={"elapsed_seconds": result.elapsed_seconds, "total_tokens": result.total_tokens,
                    "final_answer": result.final_answer or "", "error_message": result.error_message or "",
                    "tool_log": list(result.tool_log or [])},
            model=model, terminal_status=terminal_status,
        ))

    def _enqueue_swarm_update(self, spec: SubTaskSpec, result: SubAgentResult, *,
                              remaining_running: int | None = None,
                              remaining_pending: int | None = None) -> None:
        output_file = os.path.join(self.output_dir, f'{spec.id}.log') if self.output_dir else ''
        kwargs = {}
        if remaining_running is not None:
            kwargs['remaining_running'] = remaining_running
        if remaining_pending is not None:
            kwargs['remaining_pending'] = remaining_pending
        payload = format_swarm_update(
            agent_id=spec.id, swarm_run_id=self.task_id, role=spec.role, status=result.status,
            elapsed_seconds=result.elapsed_seconds, tokens=result.total_tokens,
            result=result.final_answer or '', output_file=output_file,
            error=((result.error_message or '') if result.status != SubAgentStatus.COMPLETED.value
                   else result.contract_error),
            **kwargs,
        )
        with self._lock:
            if spec.id not in self._delivered_result_ids:
                inbox_enqueue(
                    self.inbox_key, payload, priority='later', mode='swarm-update', agent_id=spec.id,
                    extra={'status': result.status, 'swarm_run_id': self.task_id,
                           'checkpoint_writer_epoch': self._checkpoint_writer_epoch},
                )

    def _publish_completion_inbox(self, spec: SubTaskSpec, result: SubAgentResult) -> None:
        with self._lock:
            started = self._scheduler.started_at_map() if self._scheduler else {}
            remaining = {s.id for s in self.specs} - self._results_by_id.keys()
            statuses = [self._unsettled_status(aid, started, self._terminated) for aid in remaining]
            running, pending = statuses.count('running'), statuses.count('pending')
            self._stalled_agents.pop(spec.id, None)
        try:
            self._enqueue_swarm_update(spec, result, remaining_running=running, remaining_pending=pending)
        except Exception as e:
            logger.error('[Master:%s] Failed to enqueue swarm-update for agent=%s: %s',
                         self.task_id, spec.id, e, exc_info=True)
        with self._lock:
            optional_pending = any(
                not c.required_for_completion and c.id not in self._results_by_id for c in self.specs)
        if (optional_pending and spec.required_for_completion and self.delivery_dependencies_settled
                and self.on_settled and not self.is_restart_suspended):
            try:
                self.on_settled()
            except Exception:
                logger.exception('[Master:%s] required-dependency continuation failed', self.task_id)

    def _on_retry_callback(self, spec: SubTaskSpec, attempt: int, err: str) -> None:
        logger.warning('[Master:%s] AGENT_RETRY agent-%s-%s attempt=%d err=%.200s',
                       self.task_id, spec.role, spec.id, attempt, err)
        if self.on_progress:
            from lib.agent_core.events import EventType, build_event
            self.on_progress(build_event(
                EventType.SWARM_AGENT_PHASE, phase='pending', status='pending',
                waitReason='capacity', agentId=spec.id,
                content=f'Retrying [{spec.role}] (attempt {attempt}): {err[:100]}',
            ))

    def _build_scheduler(self) -> StreamingScheduler:
        return StreamingScheduler(
            agent_factory=self._make_agent, rate_limiter=self.rate_limiter,
            max_parallel=self.max_parallel,
            abort_check=lambda: (self._aborted or self._stop_stalled or self.abort_check()),
            default_retries=self.max_retries, before_admission=self.before_agent_admission,
            on_agent_start=self._on_agent_start_callback,
            on_agent_complete=self._on_agent_complete_callback,
            on_retry=self._on_retry_callback, progress_beacon=self._beacon,
            max_total_agents=self.max_total_agents,
        )

    def _spawning_agent_rows(self, specs: list[SubTaskSpec]) -> list[dict]:
        return [
            {'agentId': s.id, 'role': s.role, 'objective': s.objective,
             'model': self._resolve_spec_model(s), 'depends_on': list(s.depends_on or [])}
            for s in specs
        ]

    def run_in_background(self) -> None:
        """Kick off the swarm asynchronously; returns immediately."""
        if self._scheduler is not None:
            logger.warning('[Master:%s] run_in_background called twice — ignoring', self.task_id)
            return
        self._scheduler = self._build_scheduler()
        before_enqueue = getattr(self, '_before_initial_enqueue', None)
        if before_enqueue is None:
            self._scheduler.add_specs(self.specs)
        else:
            self._before_initial_enqueue = None
            try:
                self._scheduler.add_specs(self.specs, before_enqueue=before_enqueue)
            except SwarmExecutorHandoffError:
                self._start_driver()
                raise
            except Exception:
                self._scheduler.shutdown(require_quiescence=True)
                raise
        if self.on_progress:
            self.on_progress(_orch_rust(
                "build_spawning_event", swarm_key=self.inbox_key,
                agents=self._spawning_agent_rows(self.specs), rehydrate=False, preloaded=0,
            ))
        self._start_driver()

    def _start_driver(self) -> None:
        def _driver():
            log_prefix = f'[Master:{self.task_id}]'
            t0 = time.time()
            try:
                for _spec, _result in self._scheduler.iter_completions():
                    if self._aborted or self.abort_check():
                        break
            except Exception as e:
                if isinstance(e, SwarmExecutorHandoffError):
                    self.suspend_after_handoff_refusal()
                self._driver_error = f'{type(e).__name__}: {e}'
                logger.error('%s Driver loop crashed: %s', log_prefix, e, exc_info=True)
            finally:
                try:
                    if self._scheduler.running_count > 0 and not self._beacon.is_making_progress():
                        self._stop_stalled = True
                        self._deliver_stall_verdicts()
                except Exception as e:
                    logger.warning('%s stall cancellation probe failed: %s', log_prefix, e)
                try:
                    self._scheduler.shutdown()
                except Exception as e:
                    logger.debug('%s scheduler shutdown error: %s', log_prefix, e)
                try:
                    for aid, silent, note in self._beacon.stalled_agents():
                        self._stalled_agents[aid] = {'silent_seconds': round(silent), 'note': note}
                except Exception as e:
                    logger.warning('%s stalled-agents harvest failed: %s', log_prefix, e)
                with self._lock:
                    n = len(self._results)
                    failed = sum(1 for _, r in self._results if r.status == SubAgentStatus.FAILED.value)
                    total_tokens = sum(r.total_tokens for _, r in self._results)
                    spec_ids = [s.id for s in self.specs]
                    result_statuses = {sid: p[1].status for sid, p in self._results_by_id.items()}
                    stalled_ids = list(self._stalled_agents.keys())
                computed = _snap_rust(
                    "compute_driver_outcome",
                    spec_ids=spec_ids, result_statuses=result_statuses, stalled_ids=stalled_ids,
                    total_results=n, failed_results=failed, total_tokens=total_tokens,
                    driver_error=self._driver_error, stop_stalled=bool(self._stop_stalled),
                    aborted=bool(self._aborted), restart_suspended=bool(self._restart_suspended),
                )
                elapsed = time.time() - t0
                log_event(
                    logger, logging.INFO, 'swarm.driver_done',
                    '%s Driver done — outcome=%s outcomes=%s tokens=%d elapsed=%.1fs',
                    log_prefix, computed["outcome"], computed["outcomeCounts"], total_tokens, elapsed,
                    outcome=computed["outcome"], outcome_counts=computed["outcomeCounts"],
                    reason_codes=computed["reasonCodes"], task_id=self.task_id,
                    total_tokens=total_tokens, elapsed_seconds=round(elapsed, 1),
                )
                if self.on_progress:
                    try:
                        if self._driver_error:
                            self.on_progress({
                                'type': 'swarm_phase', 'phase': 'error', 'error': self._driver_error,
                                'content': f'❌ Swarm driver error: {self._driver_error}',
                            })
                        self.on_progress(computed["progressEvent"])
                    except Exception as e:
                        logger.warning('%s terminal progress callback failed: %s', log_prefix, e, exc_info=True)
                self._terminated = True
                self._terminated_event.set()
                self._completion_event.set()
                for spec in list(self.specs):
                    release_assignment_owner(spec)
                try:
                    from lib.swarm import persistence
                    if not self._restart_suspended:
                        persistence.mark_session_terminated(
                            self.inbox_key, run_id=self.task_id,
                            checkpoint_writer_epoch=self._checkpoint_writer_epoch)
                except Exception as e:
                    logger.debug('%s mark_session_terminated failed: %s', log_prefix, e)
                try:
                    self._persist_agent_snapshot(force=True)
                except Exception as e:
                    logger.debug('%s final snapshot persist failed: %s', log_prefix, e)
                if self.on_settled and not self._restart_suspended:
                    try:
                        self.on_settled()
                    except Exception as e:
                        logger.error('%s on_settled hook failed: %s', log_prefix, e, exc_info=True)

        self._driver_thread = threading.Thread(
            target=_driver, name=f'swarm-driver-{self.task_id}', daemon=True)
        try:
            self._driver_thread.start()
        except Exception:
            self._driver_thread = None
            raise

    def rehydrate_in_background(
        self, persisted_agents: list[dict], *, resume_parent_stop: bool = False, before_enqueue=None,
    ) -> None:
        """Resume a swarm from persisted per-agent checkpoints after a restart."""
        if self._scheduler is not None:
            return
        agents_list = list(persisted_agents or [])
        by_id = {a['agent_id']: a for a in agents_list}
        spec_by_id = {s.id: s for s in self.specs}
        spec_meta = [
            {"id": s.id, "depends_on": list(s.depends_on or []), "retained_agent_id": s.retained_agent_id or ""}
            for s in self.specs
        ]
        from lib.swarm.restart_recovery import surviving_command_error
        surviving_errors = {}
        for sid in _orch_rust(
            "plan_rehydrate_surviving_candidates",
            specs=spec_meta, persisted_agents=agents_list, resume_parent_stop=bool(resume_parent_stop),
        ):
            err = surviving_command_error(by_id[sid], conv_id=self.conv_id)
            if err:
                surviving_errors[sid] = err
        plan = _snap_rust(
            "plan_rehydrate_agents", specs=spec_meta, persisted_agents=agents_list,
            resume_parent_stop=bool(resume_parent_stop), surviving_errors=surviving_errors,
        )
        restored_updates, blocked_checkpoints, resume_specs = [], [], []
        preloaded = 0

        def _preload_entry(item: dict, *, set_status: bool) -> tuple[SubTaskSpec, SubAgentResult]:
            nonlocal preloaded
            spec = spec_by_id[item["spec_id"]]
            result = self._result_from_dict(item["result"])
            if set_status:
                result.status = item["status"]
            if item["partial_output"]:
                self._recovered_partial_outputs[spec.id] = item["partial_output"]
            with self._lock:
                self._results.append((spec, result))
                self._results_by_id[spec.id] = (spec, result)
                if item["delivered"]:
                    self._delivered_result_ids.add(spec.id)
            preloaded += 1
            if item["needs_update"]:
                restored_updates.append((spec, result))
            return spec, result

        for item in plan["preloaded"]:
            _preload_entry(item, set_status=True)
        for item in plan["resume"]:
            spec = spec_by_id[item["spec_id"]]
            if not item["fresh"]:
                self._resume_results[spec.id] = dict(item["result"] or {})
                if item["messages"]:
                    self._resume_messages[spec.id] = item["messages"]
                self._resume_rounds[spec.id] = int(item["rounds_used"] or 0)
            resume_specs.append(spec)
        for item in plan["blocked_checkpoints"]:
            spec, result = _preload_entry(item, set_status=False)
            blocked_checkpoints.append((spec, result, item["messages"], int(item["rounds_used"] or 0)))

        if self._aborted:
            self._terminated = True
            self._terminated_event.set()
            return
        self._scheduler = self._build_scheduler()
        self._scheduler._completed.update(self._results_by_id)
        if resume_specs:
            try:
                accepted = self._scheduler.add_specs(resume_specs, **(
                    {'before_enqueue': before_enqueue, 'preserve_on_submit_refusal': True}
                    if before_enqueue is not None else {}))
                if before_enqueue is not None and not accepted:
                    raise SwarmExecutorHandoffError('Swarm restore had no admitted specs')
            except ValueError as e:
                if before_enqueue is not None:
                    raise
                logger.warning('[Master:%s] rehydrate add_specs cycle: %s', self.task_id, e)
        elif before_enqueue is not None:
            before_enqueue([])

        from lib.swarm.persistence import save_agent
        for spec, result, messages, rounds_used in blocked_checkpoints:
            save_agent(
                self.inbox_key, spec.id, role=spec.role, objective=spec.objective,
                status=result.status, messages=messages, result=result.to_dict(),
                rounds_used=rounds_used, run_id=self.task_id,
                checkpoint_writer_epoch=self._checkpoint_writer_epoch,
            )
        for spec, result in restored_updates:
            self._reenqueue_swarm_update(spec, result)
        if self.on_progress:
            self.on_progress(_orch_rust(
                "build_spawning_event", swarm_key=None,
                agents=self._spawning_agent_rows(resume_specs), rehydrate=True, preloaded=preloaded,
            ))
        self._start_driver()

    def _result_from_dict(self, d: dict) -> SubAgentResult:
        r = SubAgentResult(status='unknown')
        if isinstance(d, dict):
            for k in r.__dataclass_fields__:
                if k in d:
                    try:
                        setattr(r, k, d[k])
                    except Exception:
                        pass
        if not r.status:
            r.status = 'unknown'
        return r

    def _reenqueue_swarm_update(self, spec: SubTaskSpec, result: SubAgentResult) -> None:
        try:
            self._enqueue_swarm_update(spec, result)
        except Exception as e:
            logger.warning('[Master:%s] re-enqueue swarm-update for %s failed: %s',
                           self.task_id, spec.id, e)

    def mark_results_delivered(self, agent_ids: Iterable[str] | str | None) -> None:
        values = (agent_ids,) if isinstance(agent_ids, str) else (agent_ids or ())
        wanted = {str(aid) for aid in values if aid}
        if wanted:
            with self._lock:
                self._delivered_result_ids.update(wanted.intersection(self._results_by_id))

    def restore_unconsumed_results(self, agent_ids) -> None:
        with self._lock:
            self._delivered_result_ids.difference_update(agent_ids)

    def _record_run_result(self, spec: SubTaskSpec, result: SubAgentResult) -> bool:
        if (self._parent_task_proxy.get('_transientRuntime')
                or self._parent_task_proxy.get('_invocationStorageFree')):
            return True
        from lib.swarm import persistence
        try:
            recorded = persistence.save_run_result(
                owner_id=self.user_id, tenant_id=self._parent_task_proxy.get('_tenant_id'),
                conversation_id=self.conv_id or '', swarm_key=self.inbox_key,
                swarm_run_id=self.task_id, agent_id=spec.id, role=spec.role,
                objective=spec.objective, status=result.status, result=result.to_dict(),
                checkpoint_writer_epoch=self._checkpoint_writer_epoch,
            )
        except Exception:
            logger.error('[Master:%s] run result for agent %s not recorded',
                         self.task_id, spec.id, exc_info=True)
            return False
        if recorded:
            with self._lock:
                self._recorded_result_ids.add(spec.id)
        return recorded

    def record_run_results(self) -> bool:
        with self._lock:
            unrecorded = [entry for aid, entry in self._results_by_id.items()
                          if aid not in self._recorded_result_ids]
        return all([self._record_run_result(spec, result) for spec, result in unrecorded])

    def _ack_delivered(self, ids: list[str], payloads: list[dict], delivery_ack: Callable | None,
                       *, hold_lock: bool = False) -> None:
        if delivery_ack is not None:
            delivery_ack(payloads)
        if hold_lock:
            self._delivered_result_ids.update(ids)
        else:
            self.mark_results_delivered(ids)
        try:
            inbox_consume(self.inbox_key, ids)
        except Exception as e:
            logger.warning('[Master:%s] inbox consume failed: %s', self.task_id, e)
        try:
            from lib.swarm import persistence
            if delivery_ack is None:
                persistence.mark_delivered(
                    self.inbox_key, ids, task_id=self.task_id,
                    checkpoint_writer_epoch=self._checkpoint_writer_epoch)
        except Exception as e:
            logger.debug('[Master:%s] mark_delivered failed: %s', self.task_id, e)

    def await_agents(
        self, *, ids: list[str] | None = None, mode: str = 'any',
        timeout_seconds: float = 60.0, abort_check: Callable | None = None,
        pending_input_check: Callable[[], bool] | None = None,
        delivery_ack: Callable | None = None,
    ) -> dict:
        """Block until completion, timeout, cancellation, or pending input."""
        deadline = time.monotonic() + max(0.0, timeout_seconds)
        timed_out = False
        with self._lock:
            done_ids = set(self._results_by_id)
            delivered_ids = set(self._delivered_result_ids)
            known_ids = {str(s.id) for s in self.specs}
        planned = _snap_rust(
            "plan_await_state",
            ids=[str(x) for x in ids] if ids else None, mode=str(mode or 'any'),
            known_ids=list(known_ids), done_ids=list(done_ids), delivered_ids=list(delivered_ids),
        )
        mode = planned["mode"]
        requested, already_done = set(planned["requested"]), set(planned["already_done"])
        to_wait, unknown = set(planned["to_wait"]), set(planned["unknown"])
        _cancel_note = 'Swarm cancellation requested; not waiting for worker drain.'

        def _is_aborted() -> bool:
            return bool(self._aborted or self.abort_check() or (abort_check and abort_check()))

        def _cancelled_resp(comp_ids: list[str]) -> dict:
            resp = self._build_await_response(
                delivery_ack=delivery_ack, completed_ids=comp_ids, still_running=sorted(to_wait),
                unknown=sorted(unknown), mode=mode, timed_out=False, note=_cancel_note,
                awaited_ids=sorted(requested))
            resp['cancelled'] = True
            return resp

        if _is_aborted():
            self.abort()
            return _cancelled_resp(sorted(already_done))

        def _yield_pending() -> dict | None:
            if not to_wait or pending_input_check is None or not pending_input_check():
                return None
            if _is_aborted():
                self.abort()
                return None
            with self._lock:
                rem = to_wait - self._results_by_id.keys()
            if not rem:
                return None
            return _orch_rust("build_await_pending_input_response",
                              remaining_ids=list(rem), unknown=list(unknown), mode=mode)

        yielded = _yield_pending()
        if yielded is not None:
            return yielded
        if self._aborted:
            return _cancelled_resp([])

        if not to_wait:
            with self._lock:
                completed = (set(self._results_by_id) - self._delivered_result_ids) if not ids else already_done
            note = _snap_rust(
                "build_await_nothing_to_wait_note", completed_count=len(completed),
                has_ids=bool(ids), has_done=bool(done_ids), unknown=sorted(unknown))
            return self._build_await_response(
                delivery_ack=delivery_ack, completed_ids=sorted(completed), still_running=[],
                unknown=sorted(unknown), mode=mode, timed_out=False, note=note,
                awaited_ids=sorted(requested))

        swarm_terminated = False
        while True:
            if _is_aborted():
                self.abort()
                break
            with self._lock:
                done_now = set(self._results_by_id)
                if (mode == 'any' and (already_done or (to_wait & done_now))) or (
                        mode == 'all' and to_wait.issubset(done_now)):
                    break
                if self._terminated:
                    swarm_terminated = True
                    break
            yielded = _yield_pending()
            if yielded is not None:
                return yielded
            if self._aborted:
                break
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                timed_out = True
                break
            self._completion_event.wait(timeout=min(remaining, 0.1))
            self._completion_event.clear()

        with self._lock:
            done_now, delivered_now = set(self._results_by_id), set(self._delivered_result_ids)
        completed_set = already_done | (to_wait & done_now)
        if not ids:
            completed_set -= delivered_now
        still_running = sorted(to_wait - done_now)
        note = _cancel_note if self._aborted else ''
        if swarm_terminated and still_running:
            note = _snap_rust("build_await_terminated_note",
                              completed_count=len(completed_set), still_running=still_running)
        response = self._build_await_response(
            delivery_ack=delivery_ack, completed_ids=sorted(completed_set),
            still_running=still_running, unknown=sorted(unknown), mode=mode,
            timed_out=timed_out, note=note, awaited_ids=sorted(requested))
        if self._aborted:
            response['cancelled'] = True
        return response

    def _build_await_response(
        self, *, completed_ids: list[str], still_running: list[str], unknown: list[str],
        mode: str, timed_out: bool, note: str, awaited_ids: list[str] | None = None,
        delivery_ack: Callable | None = None,
    ) -> dict:
        with self._lock:
            done_now = set(self._results_by_id)
            roster = [
                {'agent_id': str(s.id), 'role': s.role,
                 'status': self._results_by_id[str(s.id)][1].status if str(s.id) in done_now else 'running'}
                for s in self.specs
            ]
            entries = {
                sid: {
                    "role": spec.role, "status": r.status, "elapsed_seconds": r.elapsed_seconds,
                    "total_tokens": r.total_tokens, "error_message": r.error_message or "",
                    "final_answer": r.final_answer or "", "contract_error": r.contract_error or "",
                }
                for sid in completed_ids if sid in self._results_by_id
                for spec, r in (self._results_by_id[sid],)
            }
            partial_outputs = {sid: self._recovered_partial_outputs[sid]
                               for sid in completed_ids if sid in self._recovered_partial_outputs}
        completed_payloads = _orch_rust(
            "build_await_completed_payloads", completed_ids=list(completed_ids),
            entries=entries, recovered_partial_outputs=partial_outputs,
        )
        out = _snap_rust(
            "build_await_response", roster=roster, completed_payloads=completed_payloads,
            completed_ids=list(completed_ids), still_running=list(still_running),
            unknown=list(unknown or []), mode=str(mode), timed_out=bool(timed_out),
            note=str(note or ""), awaited_ids=list(awaited_ids) if awaited_ids is not None else None,
            poll_wait_cap_s=int(POLL_WAIT_CAP_S),
        )
        completed_payloads = out["completed"]
        if timed_out:
            with self._lock:
                stuck_states = [
                    {"id": sid,
                     "rounds": getattr(getattr(self._agents.get(sid), 'result', None), 'rounds_used', 0),
                     "model": getattr(self._agents.get(sid), 'model', '')}
                    for sid in still_running
                ]
            diag = _snap_rust("build_await_timeout_diagnosis", still_running_states=stuck_states)
            if diag["stuck_detail"]:
                logger.warning('[Master:%s] await_agents TIMEOUT stuck-agent state: %s (%s)',
                               self.task_id, '; '.join(diag["stuck_detail"]), '; '.join(diag["diagnosis"]))
        if completed_payloads:
            self._ack_delivered([p['agent_id'] for p in completed_payloads], completed_payloads, delivery_ack)
        return out

    def get_agent_result(self, agent_id: str, *, delivery_ack: Callable | None = None) -> dict:
        with self._lock:
            if agent_id in self._results_by_id:
                spec, r = self._results_by_id[agent_id]
                payload = _snap_rust(
                    "build_get_agent_result_response", agent_id=agent_id,
                    found_entry={
                        "role": spec.role, "status": r.status, "error_message": r.error_message or "",
                        "final_answer": r.final_answer or "", "contract_error": r.contract_error or "",
                        "elapsed_seconds": r.elapsed_seconds, "total_tokens": r.total_tokens,
                        "tool_calls_made": r.tool_calls_made, "rounds_used": r.rounds_used,
                        "recovered_partial_output": self._recovered_partial_outputs.get(agent_id, ""),
                    },
                    is_running=False, is_pending=False, poll_wait_cap_s=int(POLL_WAIT_CAP_S),
                )
                self._ack_delivered([agent_id], [payload], delivery_ack, hold_lock=True)
                return payload
            running_ids = set(self._scheduler._running) if self._scheduler else set()
            pending_ids = {s.id for s in self._scheduler._pending.values()} if self._scheduler else set()
        return _snap_rust(
            "build_get_agent_result_response", agent_id=agent_id, found_entry=None,
            is_running=agent_id in running_ids, is_pending=agent_id in pending_ids,
            poll_wait_cap_s=int(POLL_WAIT_CAP_S),
        )

    def register_followup_specs(self, specs: list[SubTaskSpec], *, parent_turn_id: str = '') -> None:
        if not specs:
            return
        with self._lock:
            if parent_turn_id:
                self._snapshot_turn_ids.add(parent_turn_id)
            existing_ids = {s.id for s in self.specs}
            for s in specs:
                if s.id not in existing_ids:
                    self.specs.append(s)

    def _deliver_stall_verdicts(self) -> None:
        from lib.tasks_pkg.invocation import stop_stalled_invocation
        for agent_id, silent, _note in self._beacon.stalled_agents():
            child = getattr(self._agents.get(agent_id), '_child', None)
            if isinstance(child, dict) and child.get('status') in ('pending', 'running'):
                stop_stalled_invocation(child, silent_seconds=silent, stall_timeout=self._beacon.stall_timeout)

    def _unsettled_status(self, agent_id: str, started_at: dict, terminated: bool) -> str:
        return _snap_rust(
            "unsettled_status", agent_id=agent_id, started_ids=list(started_at),
            terminated=bool(terminated), restart_suspended=bool(self.is_restart_suspended),
            aborted=bool(getattr(self, '_aborted', False)),
            stalled_ids=list((getattr(self, '_stalled_agents', None) or {})),
        )

    @staticmethod
    def _pending_status_fields(spec: SubTaskSpec, status: str, results: dict) -> dict:
        return _snap_rust("pending_status_fields", depends_on=list(spec.depends_on or []),
                          status=str(status or ""), result_ids=list(results))

    def get_status(self, *, include_tool_timeline: bool = False) -> dict:
        with self._lock:
            started_at = self._scheduler.started_at_map() if self._scheduler else {}
            spec_rows = [self._spec_wire(spec) for spec in self.specs]
            results_wire, live_wire = {}, {}
            for spec in self.specs:
                pair = self._results_by_id.get(spec.id)
                if pair:
                    _, r = pair
                    entry = {"status": r.status, "rounds_used": r.rounds_used, "error_message": r.error_message or ""}
                    if include_tool_timeline:
                        log = getattr(r, 'tool_log', None) or []
                        entry.update(tool_log_total=len(log), tool_log=[dict(e) for e in log[-_SNAPSHOT_TOOLCALLS_CAP:]])
                    results_wire[spec.id] = entry
                else:
                    agent = self._agents.get(spec.id)
                    ag_res = getattr(agent, 'result', None) if agent else None
                    entry = {"rounds_used": ag_res.rounds_used if ag_res else 0}
                    if include_tool_timeline and ag_res is not None:
                        tail, total = self._live_tool_log(agent, tail_cap=_SNAPSHOT_TOOLCALLS_CAP)
                        entry.update(tool_log_total=total, tool_log=tail)
                    live_wire[spec.id] = entry
            return _snap_rust(
                "build_master_status", specs=spec_rows, results_by_id=results_wire, live_agents=live_wire,
                started_at_ms={sid: _epoch_ms(ts) for sid, ts in started_at.items()},
                stalled_ids=list((getattr(self, '_stalled_agents', None) or {})),
                terminated=bool(self._terminated), restart_suspended=bool(self.is_restart_suspended),
                aborted=bool(getattr(self, '_aborted', False)),
                include_tool_timeline=bool(include_tool_timeline), cap=int(_SNAPSHOT_TOOLCALLS_CAP),
            )

    def suspend_after_handoff_refusal(self) -> None:
        with self._lock:
            if not self._aborted:
                self._restart_suspended = True
        self._completion_event.set()
        if self._scheduler is not None:
            self._scheduler.cancel_pending()

    def suspend_for_restart(self) -> None:
        with self._lock:
            parent = self._parent_task_proxy
            if (self._aborted or self._terminated
                    or (parent.get('aborted') and parent.get('_abort_reason') != 'server_shutdown')):
                return
            self._restart_suspended = True
            parent.update(aborted=True, _abort_reason='server_shutdown', status='aborted')
            self._fence_wave_owners()
            for agent in self._agents.values():
                child = getattr(agent, '_child', None)
                if child is not None and not child.get('aborted'):
                    child.update(aborted=True, _abort_reason='server_shutdown')
            self._aborted = True
        self._completion_event.set()
        if self._scheduler is not None:
            self._scheduler.cancel_pending()

    def abort(self) -> None:
        with self._lock:
            self._restart_suspended = False
            self._aborted = True
            self._parent_task_proxy.update(aborted=True, _abort_reason='user_abort', status='aborted')
            self._fence_wave_owners()
            agents = list(self._agents.values())
            for spec_id, agent in self._agents.items():
                if spec_id not in self._results_by_id and not getattr(agent, '_swarm_individually_stopped', False):
                    agent._swarm_parent_stopped = True
                if getattr(agent, '_child', None) is not None:
                    agent._child.update(aborted=True, _abort_reason='user_abort')
        for agent in agents:
            if getattr(agent, '_child', None) is not None:
                agent.request_abort()
        self._completion_event.set()
        if self._scheduler is not None:
            self._scheduler.cancel_pending()

    def kill_agent(self, agent_id: str) -> bool:
        with self._lock:
            agent = self._agents.get(str(agent_id))
            if agent is not None:
                agent._swarm_individually_stopped = True
                agent._swarm_parent_stopped = False
        return agent.request_abort() if agent is not None else False

    def cancel_pending_agent(self, agent_id: str) -> bool:
        return self._scheduler.cancel_pending_spec(str(agent_id)) if self._scheduler is not None else False

    def _fence_wave_owners(self) -> None:
        for spec in self.specs:
            if spec.retained_assignment_owner is not None:
                spec.retained_assignment_owner.update(aborted=True, status='aborted')

    def wait_covers_pending_delivery(self, ids: tuple[str, ...]) -> bool:
        with self._lock:
            return bool(_orch_rust(
                "evaluate_wait_covers_pending",
                ids=[str(x) for x in ids], has_on_settled=bool(self.on_settled),
                terminated=bool(self._terminated), aborted=bool(self._aborted),
                restart_suspended=bool(self._restart_suspended), stop_stalled=bool(self._stop_stalled),
                required_spec_ids=[s.id for s in self.specs if s.required_for_completion],
                result_ids=list(self._results_by_id),
            ))

    @property
    def delivery_dependencies_settled(self) -> bool:
        with self._lock:
            return bool(_orch_rust(
                "evaluate_delivery_settled",
                required_spec_ids=[s.id for s in self.specs if s.required_for_completion],
                result_ids=list(self._results_by_id),
            ))

    @property
    def is_terminated(self) -> bool:
        return self._terminated

    @property
    def has_live_work(self) -> bool:
        return self.has_live_driver or (self._scheduler is not None and self._scheduler.running_count > 0)

    @property
    def has_live_driver(self) -> bool:
        return self._driver_thread is not None and self._driver_thread.is_alive()

    def holds_parent(self, task_id: str) -> bool:
        with self._lock:
            if not self.has_live_work:
                return False
            return (self._parent_task_proxy.get('id') == task_id
                    or any((s.retained_execution_context or {}).get('parent_task_id') == task_id
                           for s in self.specs))

    def finish_failed_activation(self) -> None:
        if self._driver_thread is None:
            self._terminated = True
            self._terminated_event.set()

    @property
    def is_draining_handoff(self) -> bool:
        return self._restart_suspended and self.has_live_work

    def wait_terminated(self) -> None:
        self._terminated_event.wait()
        if self._driver_thread is not None:
            self._driver_thread.join()
        if self._scheduler is not None:
            self._scheduler.wait_for_worker_quiescence()

    @property
    def progress_beacon(self) -> ProgressBeacon:
        return self._beacon

    @property
    def pending_count(self) -> int:
        return self._scheduler.pending_count if self._scheduler else 0

    @property
    def running_count(self) -> int:
        return self._scheduler.running_count if self._scheduler else 0

    @property
    def completed_count(self) -> int:
        with self._lock:
            return len(self._results)
