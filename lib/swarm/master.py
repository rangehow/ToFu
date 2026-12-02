"""lib/swarm/master.py — Async master orchestrator (no review, no synthesis)."""

from __future__ import annotations

from copy import deepcopy
import json
import os
import threading
import time
from collections.abc import Callable, Iterable

from lib.agent_core.task_runtime import _epoch_ms
from lib.agent_inbox import consume as inbox_consume
from lib.agent_inbox import enqueue as inbox_enqueue
from lib.agent_inbox import format_swarm_update
from lib.log import get_logger
from lib.swarm._rust_bridge import op as _rust_op
from lib.swarm.agent import SubAgent
from lib.swarm.registry import get_role_model_hint, resolve_model_for_tier
from lib.swarm.protocol import (
    ArtifactStore,
    SubAgentResult,
    SubAgentStatus,
    SubTaskSpec,
)
from lib.swarm.rate_limiter import RateLimiter
from lib.swarm.resource_policy import (
    swarm_max_parallel,
    swarm_max_retries,
)
from lib.swarm.liveness import ProgressBeacon
from lib.swarm.presentation_budget import (
    SWARM_TOOL_TIMELINE_JSON_BYTES,
    SWARM_TOOL_TIMELINE_ROW_LIMIT,
)
from lib.swarm.scheduler import StreamingScheduler, SwarmExecutorHandoffError
from lib.tools.poll import POLL_WAIT_CAP_S

logger = get_logger(__name__)
_pres_rust = _rust_op("presentation")
_snap_rust = _rust_op("snapshot")
_exec_rust = _rust_op("execution")


try:
    _SNAPSHOT_CAS_MIN_INTERVAL_S = float(
        os.environ.get('TOFU_SWARM_SNAPSHOT_MIN_INTERVAL', '8'))
except (TypeError, ValueError) as e:
    logger.debug('[Swarm] TOFU_SWARM_SNAPSHOT_MIN_INTERVAL parse failed, using default: %s', e)
    _SNAPSHOT_CAS_MIN_INTERVAL_S = 8.0


def _copy_execution_context(task: dict) -> dict:
    """Detach borrowed execution policy, excluding publication ownership."""
    from lib.tasks_pkg import workspace_delivery

    copier = getattr(workspace_delivery, 'copy_execution_context', None)
    if copier is not None:
        return deepcopy(copier(task))
    # Compatibility with the existing authority module's primitive interface.
    # Neither raw config nor the evictable/global roots authorize a workspace.
    repositories = workspace_delivery.execution_repositories(task)
    if not repositories:
        return {}
    return {
        '_workspaceExecution': {'repositories': [
            {'canonicalRoot': row['canonicalRoot'], 'workspacePath': row['workspacePath']}
            for row in repositories]},
        '_workspaceRootPolicy': deepcopy(workspace_delivery.ensure_execution_roots(task)),
    }


_RETAINED_EXECUTION_SCHEMA_V1 = 'tofu.retained-assignment-execution/v1'
_RETAINED_EXECUTION_SCHEMA = 'tofu.retained-assignment-execution/v2'


def bind_retained_assignment_context(spec: SubTaskSpec, *, parent_task: dict,
        parent_config: dict, all_tools: list, model: str, project_path: str = '',
        thinking_enabled: bool | None = None, abort_check: Callable | None = None,
        on_agent_usage: Callable | None = None) -> None:
    """Validate retained identity before using the shared assignment boundary."""
    if not spec.retained_agent_id or spec.id != spec.retained_run_id:
        raise ValueError('Retained authority requires a bound assignment')
    bind_assignment_context(spec, parent_task=parent_task, parent_config=parent_config,
        all_tools=all_tools, model=model, project_path=project_path,
        thinking_enabled=thinking_enabled, abort_check=abort_check,
        on_agent_usage=on_agent_usage)


def bind_assignment_context(spec: SubTaskSpec, *, parent_task: dict,
        parent_config: dict, all_tools: list, model: str, project_path: str = '',
        thinking_enabled: bool | None = None, abort_check: Callable | None = None,
        on_agent_usage: Callable | None = None) -> None:
    """Freeze one current-caller grant through the wave preparation boundary."""
    bind_assignment_contexts([spec], parent_task=parent_task,
        parent_config=parent_config, all_tools=all_tools, model=model,
        project_path=project_path, thinking_enabled=thinking_enabled,
        abort_check=abort_check, on_agent_usage=on_agent_usage)


def bind_assignment_contexts(specs: list[SubTaskSpec], *, parent_task: dict,
        parent_config: dict, all_tools: list, model: str, project_path: str = '',
        thinking_enabled: bool | None = None, abort_check: Callable | None = None,
        on_agent_usage: Callable | None = None, validate_only: bool = False,
        wave_owner: bool = False) -> dict[str, dict]:
    """Prepare the whole wave before publishing grants; no process-wide cache."""
    ids = [spec.id for spec in specs]
    if (any(not isinstance(spec.id, str) or not spec.id
            or (spec.retained_agent_id and spec.id != spec.retained_run_id)
            for spec in specs) or len(set(ids)) != len(ids)):
        raise ValueError('Invalid assignment identity')
    templates = {}
    prepared = []
    if validate_only:
        templates[model] = _prepare_assignment_context(
            parent_task=parent_task, parent_config=parent_config,
            all_tools=all_tools, model=model, project_path=project_path,
            thinking_enabled=thinking_enabled)
    for spec in specs:
        selected_model = spec.model_override or model
        if selected_model not in templates:
            templates[selected_model] = _prepare_assignment_context(
                parent_task=parent_task, parent_config=parent_config,
                all_tools=all_tools, model=selected_model, project_path=project_path,
                thinking_enabled=thinking_enabled)
        if not validate_only:
            context = deepcopy(templates[selected_model])
            context['assignment_id'] = spec.id
            prepared.append(context)
    from lib.tasks_pkg.native_parent import native_parent_binding
    native = native_parent_binding(parent_task) if prepared else None
    owner = (_attach_wave_owner(parent_task, ids)
             if wave_owner and prepared and native is None else None)
    for spec, context in zip(specs, prepared):
        spec.retained_execution_context = context
        spec.retained_assignment_parent = parent_task
        spec.retained_assignment_abort_check = abort_check
        spec.retained_assignment_usage = on_agent_usage
        spec.retained_assignment_native = native
        spec.retained_assignment_owner = owner
    return templates


_WAVE_OWNER_LOCK = threading.Lock()


def _attach_wave_owner(caller: dict, spec_ids: list[str]) -> dict | None:
    """Attach a follow-up wave's admission owner under the still-live caller."""
    budget = caller.get('_executionBudget')
    if budget is None or budget.records_membership():
        return None
    import uuid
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


def _prepare_assignment_context(*, parent_task: dict, parent_config: dict,
        all_tools: list, model: str, project_path: str,
        thinking_enabled: bool | None) -> dict:
    """Snapshot declared authority once, excluding credentials/runtime handles."""
    from lib.identity import PrincipalContext
    from lib.tasks_pkg.child_invocation import (
        inherit_child_config, snapshot_conversation_child_policy,
    )
    from lib.tools.contracts import tool_schema_name

    principal = PrincipalContext.from_payload(parent_task['_principalContext'])
    if principal.require_owner(context='retained assignment') != parent_task['_userId']:
        raise PermissionError('Retained assignment owner mismatch')
    # A Delegate Mode root is narrowed to orchestration tools; workers inherit
    # the ordinary policy captured before that narrowing. Identity below still
    # comes from the live parent task.
    from lib.tasks_pkg.delegate_mode import (
        delegation_config_view, delegation_policy_view,
    )
    source = dict(delegation_policy_view(parent_task))
    source['config'] = {**(source.get('config') or {}),
                        **delegation_config_view(parent_task, parent_config)}
    # A copy holding the issued port is not the live execution task; native
    # child-model admission must borrow that exact task instead.
    from lib.tasks_pkg.native_parent import share_native_parent
    share_native_parent(parent_task, source)

    tools = deepcopy(all_tools)
    names = [tool_schema_name(tool) for tool in tools]
    if any(not name for name in names) or len(set(names)) != len(names):
        raise ValueError('Retained assignment requires named, unique selected tools')
    selected_names = set(names)
    # Compile only the caller-selected catalog, not a broader parent catalog.
    source['config']['_executableToolCatalog'] = tools
    for carrier in (source, source['config']):
        for key, value in list(carrier.items()):
            if key.endswith('ByName') and isinstance(value, dict):
                carrier[key] = {name: entry for name, entry in value.items()
                                if name in selected_names}
    policy = snapshot_conversation_child_policy(source, model=model, tools=all_tools,
        project_path=project_path, thinking_enabled=thinking_enabled)
    config = deepcopy(policy['config'])
    config.update(policy['conversation_tool_policy'])
    # Search/discovery metadata is not a second, broader executable catalog.
    # v2 has one canonical schema carrier. Rebuild config's runtime view only
    # after recovery validates the known schema and the selected catalog.
    config.pop('_executableToolCatalog', None)
    config['_toolSearchCatalogSize'] = len(tools)
    for key, value in list(config.items()):
        if key.endswith('ByName') and isinstance(value, dict):
            config[key] = {name: entry for name, entry in value.items() if name in selected_names}
    workspace_source = dict(parent_task)
    # Keep the caller's workspace inputs, excluding process-private caches and
    # handles (e.g. immutable MCP search mappings cannot be deep-copied).
    workspace_source['config'] = inherit_child_config(parent_task.get('config') or {})
    execution_context = _copy_execution_context(workspace_source)
    if '_workspaceRootPolicy' not in execution_context:
        from lib.tasks_pkg.workspace_delivery import ensure_execution_roots
        execution_context['_workspaceRootPolicy'] = deepcopy(
            ensure_execution_roots(workspace_source) or {'primaryPath': '', 'roots': {}})
    context = {
        'schema': _RETAINED_EXECUTION_SCHEMA,
        'config': config, 'tools': tools,
        'model': model, 'project_path': project_path, 'thinking_enabled': thinking_enabled,
        'principal': principal.to_payload(),
        'tenant_id': parent_task.get('_tenant_id'),
        'execution_context': execution_context,
        'parent_task_id': str(parent_task['id']),
        'parent_conversation_id': str(parent_task.get('convId') or ''),
        'parent_turn_id': str(parent_task.get('_turnId') or ''),
        'parent_attempt_id': str(parent_task.get('_attemptId') or ''),
        'transient_runtime': bool(parent_task.get('_transientRuntime') or
                                  parent_task.get('_invocationStorageFree')),
    }
    from lib.tasks_pkg.requirement_source import snapshot_requirement_source
    context['requirement_source'] = snapshot_requirement_source(parent_task)
    # Freeze complete authority, including large selected catalogs and prompts.
    serialized = json.dumps(context, allow_nan=False, ensure_ascii=False,
                            separators=(',', ':'))
    return json.loads(serialized)


def _retained_assignment_proxy(spec: SubTaskSpec, session_parent: dict) -> tuple[dict, dict]:
    """Reconstruct only known frozen authority; missing restart grants deny."""
    from lib.identity import PrincipalContext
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
    if (owner != session_parent['_userId']
            or str(context.get('tenant_id') or '') != str(session_parent.get('_tenant_id') or '')
            or principal.tenant_id != (context.get('tenant_id') or None)
            or context.get('parent_conversation_id') != session_parent.get('convId', '')):
        raise PermissionError('Retained assignment scope/owner mismatch')
    names = [tool_schema_name(tool) for tool in context['tools']]
    parent = {
        'id': context['parent_task_id'], 'convId': context['parent_conversation_id'],
        '_userId': owner, '_tenant_id': context.get('tenant_id'),
        '_principalContext': principal.to_payload(), 'model': context['model'],
        'config': deepcopy(context['config']),
        '_transientRuntime': context['transient_runtime'],
        **deepcopy(context['execution_context']),
    }
    from lib.tasks_pkg.requirement_source import restore_requirement_source, snapshot_requirement_source
    source = context.get('requirement_source')
    if 'requirement_source' not in context:
        # Older accepted snapshots already retained the exact root birth.
        source = snapshot_requirement_source({**parent,
            '_turnId': context.get('parent_turn_id'),
            '_attemptId': context.get('parent_attempt_id')})
    if source is not None:
        restore_requirement_source(parent, source)
    parent['config']['_executableToolCatalog'] = deepcopy(context['tools'])
    decision = (session_parent.get('config') or {}).get('_toolOrchestration') or {}
    if str(decision.get('multiAgent') or '').lower() == 'read_only':
        parent['config']['_toolOrchestration'] = {**(parent['config'].get('_toolOrchestration') or {}),
                                                'multiAgent': 'read_only'}
    # Task-local contract ports also derive from this assignment's frozen
    # selected-tool policy on restart, never from the original session.
    documents = context['config'].get('_toolContractDocumentsByName')
    if isinstance(documents, dict):
        parent['_toolContractDocumentsByName'] = deepcopy(documents)
    current = spec.retained_assignment_parent
    if current is not None:
        current_principal = PrincipalContext.from_payload(current['_principalContext'])
        if (current_principal.to_payload() != principal.to_payload()
                or current.get('_userId') != owner
                or str(current.get('id')) != context['parent_task_id']
                or str(current.get('_tenant_id') or '') != str(context.get('tenant_id') or '')):
            raise PermissionError('Retained assignment current principal changed')
        from lib.agent_core.execution_budget import share_execution_budget
        share_execution_budget(spec.retained_assignment_owner or current, parent)
        # Bound while the caller was live: its port may since have retired,
        # which child entry refuses rather than treating as a Python parent.
        from lib.tasks_pkg.native_parent import bind_native_parent
        bind_native_parent(spec.retained_assignment_native, parent)
        from lib.tasks_pkg.worker_binding import share_conversation_worker
        share_conversation_worker(current, parent)
        if '_tool_env' in current:
            parent['_tool_env'] = current['_tool_env']
        documents = current.get('_toolContractDocumentsByName')
        if isinstance(documents, dict):
            parent['_toolContractDocumentsByName'] = deepcopy(
                {name: value for name, value in documents.items() if name in names})
    elif session_parent.get('id') == parent['id']:
        # Restart binds no caller. A session hosted by this same task's
        # reclaimed job lends that claim; another task's claim never transfers.
        from lib.tasks_pkg.worker_binding import share_conversation_worker
        share_conversation_worker(session_parent, parent)
    from lib.project_dispatch.admission import share_dispatch_root
    share_dispatch_root(current if current is not None else session_parent, parent)
    from lib.model_routing import share_request_routing_authority
    share_request_routing_authority(current if current is not None else session_parent, parent)
    return parent, context


def _checkpoint_outcome(checkpoint: dict) -> str:
    """Project durable truth without inferring success from transcript text (Rust-backed)."""
    return _snap_rust("checkpoint_outcome", checkpoint=checkpoint if isinstance(checkpoint, dict) else {})


def _result_output_fields(result: SubAgentResult, *, answer_key: str) -> dict:
    """Keep non-success evidence out of successful output field names (Rust-backed)."""
    return _snap_rust(
        "result_output_fields",
        status=str(result.status or ""),
        error_message=str(result.error_message or ""),
        final_answer=str(result.final_answer or ""),
        contract_error=str(result.contract_error or ""),
        answer_key=answer_key,
    )


def _last_assistant_text(messages: list) -> str:
    """Return the last substantive assistant text in a message list (Rust-backed)."""
    return _snap_rust("last_assistant_text", messages=list(messages or []))


def _count_file_writes(tool_log: list) -> int:
    """Count file-mutating tool calls in a sub-agent's tool_log (Rust-backed)."""
    if not tool_log:
        return 0
    return int(_pres_rust("count_file_writes", tool_log=list(tool_log)))


_SNAPSHOT_TOOLCALLS_CAP = SWARM_TOOL_TIMELINE_ROW_LIMIT
_SNAPSHOT_TOOL_TIMELINE_BYTES = SWARM_TOOL_TIMELINE_JSON_BYTES


def _timeline_json_bytes(tool_calls: list[dict]) -> int:
    """Conservative serialized size for a durable tool timeline (Rust-backed)."""
    return int(_pres_rust("json_bytes", value=tool_calls))


def _bounded_timeline_call(entry: dict, name: str) -> dict:
    """Project one checkpoint row into a bounded UI row (Rust-backed)."""
    return _pres_rust("bounded_timeline_call", entry=entry, name=str(name or ""))


def _fit_timeline_byte_budget(tool_calls: list[dict], omitted: int):
    """Prefer recent detail, then recent rows, under the hard JSON ceiling (Rust-backed)."""
    res = _pres_rust(
        "fit_timeline_byte_budget",
        calls=list(tool_calls),
        omitted=int(omitted),
        budget_bytes=SWARM_TOOL_TIMELINE_JSON_BYTES,
    )
    return res["calls"], int(res["omitted"])


def _snapshot_tool_timeline(tool_log: list):
    """Derive (tools, tool_calls, omitted) from tool_log (Rust-backed)."""
    if not tool_log:
        return [], [], 0
    res = _pres_rust("snapshot_tool_timeline", tool_log=list(tool_log))
    return res["names"], res["calls"], int(res["omitted"])


# ═══════════════════════════════════════════════════════════
#  Sub-agent factory (replaces lib/swarm/compat.py:spawn_sub_agent)
# ═══════════════════════════════════════════════════════════

def _build_sub_agent(spec: SubTaskSpec, *,
                     parent_task: dict,
                     all_tools: list,
                     model: str,
                     thinking_enabled: bool | None,
                     on_event: Callable | None,
                     abort_check: Callable | None,
                     project_path: str,
                     artifact_store: ArtifactStore | None,
                     output_file: str = '',
                     swarm_key: str = '',
                     swarm_run_id: str = '') -> SubAgent:
    """Construct a SubAgent. Does not start execution."""
    logger.info('[Master:Spawn] id=%s role=%s model=%s objective=%.80s deps=%s',
                spec.id, spec.role, model or '(default)',
                spec.objective, spec.depends_on or [])
    agent = SubAgent(
        spec,
        parent_task=parent_task,
        all_tools=all_tools,
        model=model,
        thinking_enabled=thinking_enabled,
        on_event=on_event,
        abort_check=abort_check,
        project_path=project_path,
        artifact_store=artifact_store,
    )
    if output_file:
        # SubAgent itself writes streaming output to ``output_file`` when
        # the attribute is present. See lib/swarm/agent.py for the hook.
        agent.output_file = output_file
    if swarm_key:
        # Enables the SubAgent's round-boundary DB checkpoint (durable resume).
        agent.swarm_key = swarm_key
        agent.swarm_run_id = swarm_run_id
    return agent


# ═══════════════════════════════════════════════════════════
#  MasterOrchestrator
# ═══════════════════════════════════════════════════════════

class MasterOrchestrator:
    """Owns a conversation-scoped swarm spawned by one main task."""

    def __init__(self, task_id: str, conv_id: str, specs: list[SubTaskSpec], *,
                 user_id,
                 project_path: str = '',
                 model: str = '',
                 thinking_enabled: bool | None = None,
                 search_mode: str = 'multi',
                 on_progress: Callable | None = None,
                 abort_check: Callable | None = None,
                 all_tools: list | None = None,
                 max_parallel: int = 8,
                 max_retries: int = 1,
                 output_dir: str = '',
                 parent_config: dict | None = None,
                 parent_task: dict | None = None,
                 inbox_key: str = '',
                 on_settled: Callable | None = None,
                 on_agent_usage: Callable | None = None,
                 before_agent_admission: Callable[[], None] | None = None):
        self.task_id = task_id
        self.conv_id = conv_id
        self.user_id = user_id
        # Origin identities survive removal of the root from the live
        # registry and narrow detached reads, including branch-lane turns.
        parent_turn_id = str((parent_task or {}).get('_turnId') or '')
        self._snapshot_turn_ids: set[str] = {parent_turn_id} if parent_turn_id else set()
        # Per-child completion hook folding the child's bill into the spawning
        self.on_agent_usage = on_agent_usage
        # Fired ONCE from the driver thread when the swarm terminates (all
        self.on_settled = on_settled
        self.continuation_source = (parent_config or {}).get('_swarmContinuationSource') or task_id
        # The model-facing inbox is keyed by the STABLE swarm key (conv id
        self.inbox_key = inbox_key or conv_id or task_id
        self.specs = list(specs)
        self.project_path = project_path
        self.model = model
        self.thinking_enabled = thinking_enabled
        self.search_mode = search_mode
        self.on_progress = on_progress
        self.abort_check = abort_check or (lambda: False)
        from lib.tasks_pkg.invocation_cancellation import ChildCancellationScope
        self._child_cancellation = ChildCancellationScope(
            lambda: self._aborted or self.abort_check())

        self.before_agent_admission = before_agent_admission
        self.all_tools = all_tools or []
        parallel_ceiling = swarm_max_parallel()
        retry_ceiling = swarm_max_retries()
        try:
            self.max_parallel = max(
                1, min(int(max_parallel), parallel_ceiling))
        except (TypeError, ValueError, OverflowError):
            self.max_parallel = parallel_ceiling
        try:
            self.max_retries = max(
                0, min(int(max_retries), retry_ceiling))
        except (TypeError, ValueError, OverflowError):
            self.max_retries = retry_ceiling
        self.max_total_agents = 0

        # Per-agent streaming output directory. Each sub-agent will stream
        self.output_dir = output_dir

        logger.info('[Master:%s] Init — %d specs model=%s parallel=%d retries=%d output_dir=%s',
                    task_id, len(specs), model or '(default)',
                    self.max_parallel, self.max_retries,
                    self.output_dir or '(none)')
        for i, s in enumerate(specs):
            logger.debug('[Master:%s]   Spec[%d] id=%s role=%s deps=%s obj=%.120s',
                         task_id, i, s.id, s.role, list(s.depends_on or []),
                         s.objective)

        # Shared state
        self.artifact_store = ArtifactStore()
        self.rate_limiter = RateLimiter(
            max_concurrent=self.max_parallel,
            owner_key=user_id,
        )

        # Rehydrate installs the acknowledged epoch before preparing any child.
        # A constructed child captures it; late writers never refresh it.
        self._checkpoint_writer_epoch = 0
        self._agents: dict[str, SubAgent] = {}
        self._results: list[tuple[SubTaskSpec, SubAgentResult]] = []
        self._results_by_id: dict[str, tuple[SubTaskSpec, SubAgentResult]] = {}
        # Legacy checkpoints may have prose without a canonical final answer.
        # Keep it available to result reads without turning it into success.
        self._recovered_partial_outputs: dict[str, str] = {}
        self._lock = threading.Lock()
        # The background-activity read answers from these, never from storage.
        from lib.swarm.message_receipts import ResidentReceipts
        self.resident_receipts = ResidentReceipts()
        self._aborted = False

        self._restart_suspended = False
        # Internal cancellation used when the shared liveness beacon has
        self._stop_stalled = False

        # Throttle for the DEDICATED full-blob snapshot CAS write (write-amp
        self._last_snapshot_cas = float('-inf')
        self._snapshot_cas_lock = threading.Lock()

        # Listeners woken when ANY agent completes (used by await_agents).
        self._completion_event = threading.Event()
        # Results already shown to the parent model, either synchronously by
        self._delivered_result_ids: set[str] = set()
        # Settled results already recorded as durable run results (keyed by
        # swarm_run_id). Teardown records the rest before reclaiming rows.
        self._recorded_result_ids: set[str] = set()

        # Detached parent identity and input policy for child creation.
        self._parent_task_proxy = {
            'id':           (parent_task or {}).get('id') or task_id,
            'convId':       conv_id,
            '_userId':      user_id,
            '_tenant_id':   (parent_task or {}).get('_tenant_id', (parent_config or {}).get('_tenant_id')),
            'config':       deepcopy(parent_config or {}),
            'model':        (parent_config or {}).get('model') or model,
        }
        if parent_task is not None:
            self._parent_task_proxy.update(_copy_execution_context(parent_task))
        for field in ('_principalContext', '_transientRuntime', '_invocationStorageFree'):
            value = (parent_task or {}).get(field, (parent_config or {}).get(field))
            if value is not None:
                self._parent_task_proxy[field] = value
        for field in ('_tool_env', '_toolContractDocumentsByName'):
            if field in (parent_task or {}):
                self._parent_task_proxy[field] = parent_task[field]

        # Keep execution handles outside declared durable input. Startup and
        # Continue rebind these ports, not a serialized copy inside config.
        for field in ('_principalContext', '_tool_env', '_invocationEventSink', '_executionBudget'):
            self._parent_task_proxy['config'].pop(field, None)
        if parent_task is not None:
            from lib.agent_core.execution_budget import share_execution_budget
            share_execution_budget(parent_task, self._parent_task_proxy)
            from lib.project_dispatch.admission import share_dispatch_root
            share_dispatch_root(parent_task, self._parent_task_proxy)
            from lib.model_routing import share_request_routing_authority
            share_request_routing_authority(parent_task, self._parent_task_proxy)
            # A spawned swarm is fire-and-forget: sub-agents keep running (and
            from lib.tasks_pkg.native_parent import resolve_native_parent, share_native_parent
            budget = self._parent_task_proxy.get('_executionBudget')
            if budget is not None and resolve_native_parent(parent_task)[0] is None:
                self._promote_proxy_to_budget_root(budget, parent_task)
            share_native_parent(parent_task, self._parent_task_proxy)
            # Births under a durable spawning attempt require its live claim.
            from lib.tasks_pkg.worker_binding import share_conversation_worker
            share_conversation_worker(parent_task, self._parent_task_proxy)
            from lib.tasks_pkg.requirement_source import requirement_source
            source = requirement_source(parent_task)
            if source is not None:
                self._parent_task_proxy['_turnRequirementSource'] = source.validate(self._parent_task_proxy)
        worker = self._parent_task_proxy.get('_conversationWorkerContext')
        if worker is not None:
            # The spawning attempt's job keeps this claim after its Turn
            # settles (turn_handoff.hold_detached_swarm). A Stop of that job
            # reaches workers through the same observer as a caller abort.
            caller_abort = self.abort_check
            self.abort_check = lambda: bool(caller_abort() or worker.cancellation_requested)

        self._scheduler: StreamingScheduler | None = None
        self._driver_thread: threading.Thread | None = None
        self._terminated = False  # set when driver thread exits
        self._terminated_event = threading.Event()
        #: Set when the driver loop crashed (``_driver`` except branch). The
        #: terminal ``swarm_phase`` emission carries it so the panel renders
        #: Failed-with-reason instead of a green Complete over crashed work.
        self._driver_error: str | None = None

        #: THE shared liveness fact for this swarm (lib/swarm/liveness.py).
        self._beacon = ProgressBeacon()

        #: spec_id → {'silent_seconds', 'note'} for agents the beacon JUDGED
        self._stalled_agents: dict[str, dict] = {}

        # Rehydration: agent_id → persisted ``messages`` array. When set
        self._resume_messages: dict[str, list] = {}
        # Agent id -> number of rounds completed by its durable checkpoint.
        self._resume_rounds: dict[str, int] = {}

        self._resume_results: dict[str, dict] = {}

    def _promote_proxy_to_budget_root(self, budget, parent_task) -> None:
        """Re-root the shared execution-budget account onto this session proxy."""
        proxy = self._parent_task_proxy
        with budget._lock:
            same_id = proxy['id'] == parent_task['id']
            old_root = budget._active.get(budget.root_id)
            proxy['status'] = 'running'
            proxy['aborted'] = False
            proxy['config']['executionLimits'] = dict(budget.limits)
            # Move recorded consumption/ordinals off the old root identity onto
            # the proxy id. When ids coincide these maps are already keyed by
            # that id, so pop-with-default just reads the existing values.
            from lib.agent_core.execution_budget import tokens as _budget_tokens
            model_tokens = budget._model_tokens.pop(budget.root_id, _budget_tokens(parent_task.get('usage')))
            control_calls = budget._control_tool_calls.pop(budget.root_id, 0)
            model_ordinal = budget._actor_model_ordinals.pop(budget.root_id, 0)
            tool_ordinal = budget._actor_tool_ordinals.pop(budget.root_id, 0)
            if not same_id:
                budget._active.pop(budget.root_id, None)
            budget._model_tokens[proxy['id']] = model_tokens
            budget._control_tool_calls[proxy['id']] = control_calls
            budget._actor_model_ordinals[proxy['id']] = model_ordinal
            budget._actor_tool_ordinals[proxy['id']] = tool_ordinal
            budget._active[proxy['id']] = proxy
            budget.root_id = proxy['id']
            proxy['_executionBudgetControlTaskId'] = proxy['id']
            # The old chat task must no longer be the admission authority for
            if not same_id and old_root is not None and old_root.get('_executionBudget') is budget:
                old_root.pop('_executionBudget', None)

    # ── Model resolution (mirrors SubAgent._resolve_model) ──

    def _resolve_spec_model(self, spec: SubTaskSpec) -> str:
        """Project worker selection; only unresolved roster entries use hints."""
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
        tier = get_role_model_hint(spec.role)
        provider_id = parent['config'].get(
            '_pinned_provider_id', '')
        return resolve_model_for_tier(
            tier,
            model,
            role=spec.role,
            provider_id=provider_id,
            owner_user_id=self.user_id,
            tenant_id=parent.get('_tenant_id'),
        )

    # ── Agent factory used by StreamingScheduler ──────

    def _make_agent(self, spec: SubTaskSpec) -> SubAgent:

        parent, tools, model = self._parent_task_proxy, self.all_tools, self.model
        project_path, thinking = self.project_path, self.thinking_enabled
        abort = self._child_cancellation
        if spec.retained_agent_id or spec.retained_execution_context is not None:
            parent, context = _retained_assignment_proxy(spec, self._parent_task_proxy)
            tools, model = context['tools'], context['model']
            project_path, thinking = context['project_path'], context['thinking_enabled']
            # The original caller's normal finish must not cancel a later turn.
            # Whole-session Stop still does; this assignment observes its caller.
            def abort():
                current = spec.retained_assignment_parent or {}
                event = current.get('abort_event')
                check = spec.retained_assignment_abort_check

                if spec.retained_assignment_parent is None:
                    # Restart's explicitly rebound caller port, never old
                    # dialogue or a serialized cancellation handle.
                    return bool(self._aborted or self.abort_check())
                caller_stop = (check() if check else (
                    current.get('status') not in {'done', 'completed', 'failed', 'error', 'cancelled'}
                    and event and event.is_set()))
                return bool(self._aborted or current.get('aborted') or caller_stop)
        out_path = ''
        if self.output_dir:
            out_path = os.path.join(self.output_dir, f'{spec.id}.log')
        agent = _build_sub_agent(
            spec,
            parent_task=parent,
            all_tools=tools,
            model=model,
            thinking_enabled=thinking,
            on_event=self.on_progress,
            # Owner Stop only. A wedged child receives the shared liveness
            abort_check=abort,
            project_path=project_path,
            artifact_store=self.artifact_store,
            output_file=out_path,
            swarm_key=self.inbox_key,
            swarm_run_id=self.task_id,
        )
        agent._checkpoint_writer_epoch = getattr(self, '_checkpoint_writer_epoch', 0)

        if ((spec.retained_agent_id or spec.retained_execution_context is not None)
                and not context['transient_runtime']):
            from lib.swarm.run_messages import binding_for
            # Mailbox identity is the existing swarm run, not the current caller.
            agent._assignment_message_binding = binding_for(
                self._parent_task_proxy, spec, self.inbox_key, run_id=self.task_id)
        # ── Durable resume: seed the conversation from the checkpoint so the
        #    agent continues from its last completed round instead of starting
        #    over. The interrupted (uncheckpointed) round is naturally re-run.
        resume = self._resume_messages.get(spec.id)
        resume_rounds = max(0, int(self._resume_rounds.get(spec.id, 0) or 0))
        if spec.retained_agent_id:
            # Validate the durable reservation even on restart. Dialogue and
            # cached checkpoints cannot stand in for a current busy binding.
            from lib.swarm.retained_repository import RetainedAgentRepository
            repository = RetainedAgentRepository(
                self.user_id,
                tenant_id=str(self._parent_task_proxy.get('_tenant_id') or ''))
            found = repository.get(spec.retained_scope, spec.retained_agent_id)
            if (found is None or found[0].get('state') != 'busy'
                    or found[0].get('run_id') != spec.retained_run_id):
                raise RuntimeError('Retained agent assignment was superseded')

            def bind_session(value):
                if (value.get('state') != 'busy'
                        or value.get('run_id') != spec.retained_run_id):
                    raise RuntimeError('Retained agent assignment was superseded')
                # Coordination identity is actual session authority, not the
                # current delegating task id carried by execution provenance.
                value['run_session_id'] = self.task_id
                value['run_conversation_id'] = self.conv_id
                return value
            found_value = found[0]
            if (found_value.get('run_session_id') != self.task_id
                    or found_value.get('run_conversation_id') != self.conv_id):
                found_value = repository.change(spec.retained_scope,
                                               spec.retained_agent_id, bind_session)
        if resume:
            agent.restore_checkpoint(resume, resume_rounds,
                self._resume_results.get(spec.id))
        elif spec.retained_agent_id:
            # Fresh assignment adds its objective once; restart does not.
            prior = found_value.get('messages') or []
            if prior:
                agent.restore_checkpoint(prior + [{
                    'role': 'user',
                    'content': spec.objective + (
                        '\n\n## Context\n' + spec.context if spec.context else ''),
                }], 0)
        # Share THE liveness record with this agent: every token / tool call it
        # makes must land on the same beacon the driver and the TTL sweep read,
        # otherwise we would just have created a fourth private clock.
        agent.progress_beacon = self._beacon
        if getattr(self, '_sql_run_identity', None) is not None and self.before_agent_admission is not None:
            agent._recovery_dispatch_guard = self.before_agent_admission
        with self._lock:
            self._agents[spec.id] = agent
        return agent

    # ── Durable agent snapshot (reload-faithful swarm panel) ──────────

    @property
    def is_restart_suspended(self) -> bool:
        return getattr(self, '_restart_suspended', False)

    def _build_agent_snapshot(self) -> dict:
        """Build the durable per-agent snapshot for the swarm panel (Rust-backed)."""
        with self._lock:
            results = dict(self._results_by_id)
            started_at = (self._scheduler.started_at_map()
                          if self._scheduler else {})
            specs = list(self.specs)
            terminated = self._terminated

        restart_suspended = bool(getattr(self, '_restart_suspended', False))
        spec_rows = [
            {
                "id": spec.id,
                "role": spec.role,
                "model": self._resolve_spec_model(spec),
                "objective": spec.objective,
                "required_for_completion": spec.required_for_completion,
                "depends_on": list(spec.depends_on or []),
            }
            for spec in specs
        ]
        results_wire = {}
        for spec in specs:
            pair = results.get(spec.id)
            if pair is not None:
                _, result = pair
                results_wire[spec.id] = {
                    "status": result.status,
                    "error_message": result.error_message or "",
                    "elapsed_seconds": result.elapsed_seconds,
                    "total_tokens": result.total_tokens or 0,
                    "rounds_used": result.rounds_used,
                    "final_answer": (result.final_answer or ''),
                    "tool_log": list(result.tool_log or []),
                    "resolved_model": (getattr(self._agents.get(spec.id), 'model', '')
                                       or self._resolve_spec_model(spec)),
                }
        live_wire = {}
        for spec in specs:
            if spec.id in results:
                continue
            live_agent = self._agents.get(spec.id)
            if live_agent is None:
                continue
            live_result = getattr(live_agent, 'result', None)
            if live_result is None:
                continue
            live_lock = getattr(live_agent, '_tool_log_lock', None)
            if live_lock is not None:
                with live_lock:
                    live_log = list(live_result.tool_log or [])
            else:
                live_log = list(live_result.tool_log or [])
            live_wire[spec.id] = {
                "tool_log": live_log,
                "total_tokens": int(getattr(live_result, 'total_tokens', 0) or 0),
                "rounds_used": int(getattr(live_result, 'rounds_used', 0) or 0),
            }
        started_at_ms = {sid: _epoch_ms(ts) for sid, ts in started_at.items()}
        snap = _snap_rust(
            "build_agent_snapshot",
            specs=spec_rows,
            results_by_id=results_wire,
            live_agents=live_wire,
            started_at_ms=started_at_ms,
            stalled_agents=dict(getattr(self, '_stalled_agents', None) or {}),
            terminated=bool(terminated),
            restart_suspended=restart_suspended,
            aborted=bool(getattr(self, '_aborted', False)),
            task_id=str(self.task_id),
        )
        from lib.swarm.message_receipts import snapshot_receipts
        message_snapshot = snapshot_receipts(self, snap['agents'], specs)
        snap.update(message_snapshot)
        return snap

    def persist_message_receipts(self) -> None:
        """Project a committed receipt into the existing durable spawn snapshot."""
        self._persist_agent_snapshot(force=True)

    def _persist_agent_snapshot(self, *, force: bool = False,
                                cas: bool = True) -> None:
        """Write the current agent snapshot durably onto the spawn round."""
        try:
            snapshot = self._build_agent_snapshot()
            agent_ids = [a['id'] for a in snapshot.get('agents') or []]
            if not agent_ids:
                return
            from lib.swarm import snapshot as _snap

            agent_id_set = set(agent_ids)

            # (1) Stamp the live task's spawn round(s), if reachable. The stamp
            try:
                from lib.tasks_pkg.manager.runtime import chat_task_runtime

                def _stamp_task(task):
                    for round_record in task.get('toolRounds') or []:
                        handle_ids = (
                            _snap.matching_snapshot_ids(round_record, snapshot) & agent_id_set
                        )
                        if handle_ids:
                            _snap.stamp_round(
                                round_record,
                                _snap.filter_snapshot(snapshot, handle_ids),
                            )

                chat_task_runtime.update_matching(
                    predicate=lambda task: (
                        task.get('convId') == self.conv_id
                        and int(task.get('_userId') or 0) == int(self.user_id)
                    ),
                    updater=_stamp_task,
                )
            except Exception as e:
                logger.debug('[Master:%s] live-task snapshot stamp skipped: %s',
                             self.task_id, e)

            # (2) Durable CAS write into settled turn projections (covers the
            if not cas:
                return
            now = time.monotonic()
            with self._snapshot_cas_lock:
                due = force or (now - self._last_snapshot_cas
                                >= _SNAPSHOT_CAS_MIN_INTERVAL_S)
                if due:
                    self._last_snapshot_cas = now
            if not due:
                logger.debug('[Master:%s] snapshot CAS throttled (%.1fs since '
                             'last, interval=%.0fs) — live stamp kept, projection '
                             'deferred', self.task_id,
                             now - self._last_snapshot_cas,
                             _SNAPSHOT_CAS_MIN_INTERVAL_S)
                return
            with self._lock:
                snapshot_turn_ids = tuple(sorted(self._snapshot_turn_ids))
            _snap.persist_snapshot_to_conversation(
                self.conv_id, agent_ids, snapshot, user_id=self.user_id,
                turn_ids=snapshot_turn_ids or None)
        except Exception as e:
            logger.warning('[Master:%s] agent snapshot persist failed: %s',
                           self.task_id, e, exc_info=True)

    # ── Scheduler callbacks ────────────────────────────

    def _on_agent_start_callback(self, spec: SubTaskSpec) -> None:
        # Echo to app.log using the same `agent-{role}-{id}` token the
        # SubAgent itself logs with — lets a user copy the ID chip from
        # the UI swarm panel and grep every transition in one shot.
        logger.info('[Master:%s] AGENT_START agent-%s-%s role=%s objective=%.120s',
                    self.task_id, spec.role, spec.id, spec.role, spec.objective)
        # Roster snapshot at agent START (live-task stamp only): the first
        self._persist_agent_snapshot(cas=False)
        if self.on_progress:
            # NOTE: ``objective`` is sent to the UI agent card and is
            self.on_progress({
                'type': 'swarm_agent_phase', 'phase': 'running',
                'content': f'▶️ Starting [{spec.role}]: {spec.objective[:60]}',
                'agentId': spec.id, 'role': spec.role,
                'objective': spec.objective,
                'model': self._resolve_spec_model(spec),
            })

    def _on_agent_complete_callback(self, spec: SubTaskSpec,
                                     result: SubAgentResult) -> None:
        # Compatibility repair for results persisted by older workers, which
        # could label an LLM exception ``completed`` when a prior round left
        # partial prose. An explicit error always wins over that stale label.
        terminal_status = (
            SubAgentStatus.FAILED.value
            if (result.status == SubAgentStatus.COMPLETED.value
                and result.error_message)
            else result.status)
        if terminal_status != result.status:
            result.status = terminal_status
        logger.info('[Master:%s] AGENT_COMPLETE agent-%s-%s status=%s elapsed=%.1fs tokens=%d rounds=%d',
                    self.task_id, spec.role, spec.id,
                    terminal_status, result.elapsed_seconds,
                    result.total_tokens, result.rounds_used)
        # Retry a missing terminal mailbox fence even for duplicate callbacks.
        # The worker's required terminal checkpoint independently rejects sends.
        if not (self._restart_suspended and result.status in ('cancelled', 'interrupted')):
            try:
                if not (self._parent_task_proxy.get('_transientRuntime') or self._parent_task_proxy.get('_invocationStorageFree')):
                    from lib.swarm.run_messages import binding_for, RunMessageRepository
                    RunMessageRepository(binding_for(self._parent_task_proxy, spec, self.inbox_key,
                                                     run_id=self.task_id), checkpoint_writer_epoch=getattr(
                                                         self, '_checkpoint_writer_epoch', 0)).close()
            except Exception:
                logger.warning('[Master:%s] terminal mailbox fence uncertain agent=%s',
                               self.task_id, spec.id, exc_info=True)
        # Canonical completion precedes every fallible presentation adapter.
        # Duplicate callbacks cannot grow history or resurrect consumed inbox rows.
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
                    'prompt_tokens': result.prompt_tokens,
                    'completion_tokens': result.completion_tokens,
                    'total_tokens': result.total_tokens,
                    'cost_usd': result.cost_usd,
                }, int(result.tool_calls_made or 0))
            except Exception as e:
                logger.warning('[Master:%s] child usage rollup failed for %s: %s',
                               self.task_id, spec.id, e)

        # Durable before the model is told: a <swarm-update> names this run,
        # and the run result must outlive the conversation-keyed session rows.
        self._record_run_result(spec, result)
        self._publish_completion_inbox(spec, result)
        self._completion_event.set()
        try:
            self._persist_agent_snapshot()
        except Exception:
            logger.warning('[Master:%s] completion snapshot failed',
                           self.task_id, exc_info=True)
        try:
            self._emit_agent_complete(spec, result, terminal_status)
        except Exception:
            logger.warning('[Master:%s] completion progress callback failed',
                           self.task_id, exc_info=True)

        if spec.retained_agent_id or spec.retained_execution_context is not None:
            # Completed scheduler specs are retained for coordination history,
            # not as a registry of old caller tasks, locks and callbacks.
            spec.retained_assignment_parent = None
            spec.retained_assignment_abort_check = None
            spec.retained_assignment_usage = None
            spec.retained_assignment_native = None
            release_assignment_owner(spec)
    def _emit_agent_complete(self, spec: SubTaskSpec,
                            result: SubAgentResult, terminal_status: str) -> None:
        if not self.on_progress:
            return
        model = (getattr(self._agents.get(spec.id), 'model', '')
                 or self._resolve_spec_model(spec))
        self.on_progress(_snap_rust(
            "build_agent_complete_event",
            spec={"id": spec.id, "role": spec.role, "objective": spec.objective},
            result={
                "elapsed_seconds": result.elapsed_seconds,
                "total_tokens": result.total_tokens,
                "final_answer": result.final_answer or "",
                "error_message": result.error_message or "",
                "tool_log": list(result.tool_log or []),
            },
            model=model,
            terminal_status=terminal_status,
        ))

    def _publish_completion_inbox(self, spec: SubTaskSpec,
                                  result: SubAgentResult) -> None:
        with self._lock:
            # In-flight pool membership includes waiters and this just-settled
            # child. Only admitted, not-yet-settled IDs count as running.
            started = (self._scheduler.started_at_map() if self._scheduler else {})
            remaining = {s.id for s in self.specs} - self._results_by_id.keys()
            statuses = [self._unsettled_status(agent_id, started, self._terminated)
                        for agent_id in remaining]
            running = statuses.count('running')
            pending = statuses.count('pending')
            # A result EXISTS for this agent now — it was never stuck, just
            if self._stalled_agents.pop(spec.id, None) is not None:
                logger.info('[Master:%s] agent %s recovered after a stall '
                            'verdict — snapshot self-heals to done',
                            self.task_id, spec.id)

        # 3) Push <swarm-update> to the model inbox so the main agent sees it
        #    on its next round. Errors here must NEVER kill the master thread.
        try:
            output_file = ''
            if self.output_dir:
                output_file = os.path.join(self.output_dir, f'{spec.id}.log')
            payload = format_swarm_update(
                agent_id=spec.id,
                swarm_run_id=self.task_id,
                role=spec.role,
                status=result.status,
                elapsed_seconds=result.elapsed_seconds,
                tokens=result.total_tokens,
                result=result.final_answer or '',
                output_file=output_file,
                remaining_running=running,
                remaining_pending=pending,
                error=((result.error_message or '') if result.status != SubAgentStatus.COMPLETED.value
                       else result.contract_error),
            )
            # Only the bounded, callback-free inbox operation runs under the
            with self._lock:
                if spec.id not in self._delivered_result_ids:
                    inbox_enqueue(self.inbox_key, payload,
                                  priority='later', mode='swarm-update',
                                  agent_id=spec.id, extra={'status': result.status,
                                      'swarm_run_id': self.task_id,
                                      'checkpoint_writer_epoch': self._checkpoint_writer_epoch})
        except Exception as e:
            logger.error('[Master:%s] Failed to enqueue swarm-update for agent=%s: %s',
                         self.task_id, spec.id, e, exc_info=True)

        # Resume through the existing callback when required work settles,
        # even if optional exploration is still running. Inbox publication
        # precedes the wake; the shared continuation authority deduplicates it.
        with self._lock:
            optional_pending = any(not candidate.required_for_completion
                and candidate.id not in self._results_by_id for candidate in self.specs)
        if (optional_pending and spec.required_for_completion and self.delivery_dependencies_settled
                and self.on_settled and not getattr(self, '_restart_suspended', False)):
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
            agent_factory=self._make_agent,
            rate_limiter=self.rate_limiter,
            max_parallel=self.max_parallel,
            abort_check=lambda: (
                self._aborted or self._stop_stalled or self.abort_check()),
            default_retries=self.max_retries,

            before_admission=self.before_agent_admission,
            on_agent_start=self._on_agent_start_callback,
            on_agent_complete=self._on_agent_complete_callback,
            on_retry=self._on_retry_callback,
            progress_beacon=self._beacon,
            max_total_agents=self.max_total_agents,
        )

    # ── Non-blocking entry point ─────────────────────

    def run_in_background(self) -> None:
        """Kick off the swarm asynchronously; returns immediately."""
        if self._scheduler is not None:
            logger.warning('[Master:%s] run_in_background called twice — ignoring',
                           self.task_id)
            return

        self._scheduler = self._build_scheduler()

        # Add specs synchronously: ``add_specs`` validates the DAG and
        before_enqueue = getattr(self, '_before_initial_enqueue', None)
        if before_enqueue is None:
            accepted = self._scheduler.add_specs(self.specs)
        else:
            self._before_initial_enqueue = None
            try:
                accepted = self._scheduler.add_specs(self.specs, before_enqueue=before_enqueue)
            except SwarmExecutorHandoffError:
                # A partial physical handoff still needs the ordinary driver
                # to drain results and settle any peers already in execution.
                self._start_driver()
                raise
            except Exception:
                self._scheduler.shutdown(require_quiescence=True)
                raise
        if len(accepted) != len(self.specs):
            logger.warning(
                '[Master:%s] add_specs deduplicated %d → %d on first add — '
                'this is unexpected for a fresh session',
                self.task_id, len(self.specs), len(accepted))

        if self.on_progress:
            # ``objective`` populates the agent cards in the swarm panel
            # — full text, no truncation. CSS handles wrapping.
            self.on_progress({
                'type': 'swarm_phase', 'phase': 'spawning',
                'content': f'🚀 Spawning {len(self.specs)} agent(s) (async)…',
                # Frontend stamps this onto the panel; the reconciler probes
                # the status route with it (the key that always resolves).
                'swarmKey': self.inbox_key,
                'agents': [
                    {'agentId': s.id, 'role': s.role,
                     'objective': s.objective,
                     'model': self._resolve_spec_model(s),
                     'depends_on': list(s.depends_on or [])}
                    for s in self.specs
                ],
            })

        self._start_driver()

    def _start_driver(self) -> None:
        """Spawn the daemon driver thread that drains the scheduler."""
        def _driver():
            log_prefix = f'[Master:{self.task_id}]'
            t0 = time.time()
            try:
                # Drain the scheduler's completion stream. We don't actually
                for _spec, _result in self._scheduler.iter_completions():
                    if self._aborted or self.abort_check():
                        break
            except Exception as e:
                if isinstance(e, SwarmExecutorHandoffError):
                    # The driver owns teardown after activation returned. Keep
                    # the exact cut and stop unentered work without settling it.
                    self.suspend_after_handoff_refusal()
                self._driver_error = f'{type(e).__name__}: {e}'
                logger.error('%s Driver loop crashed: %s', log_prefix, e, exc_info=True)
            finally:
                # iter_completions returns on a liveness verdict, but returning
                try:
                    if (self._scheduler.running_count > 0
                            and not self._beacon.is_making_progress()):
                        self._stop_stalled = True
                        logger.warning(
                            '%s propagating stall verdict to %d running '
                            'agent(s) before scheduler shutdown',
                            log_prefix, self._scheduler.running_count)
                        self._deliver_stall_verdicts()
                except Exception as e:
                    logger.warning('%s stall cancellation probe failed: %s',
                                   log_prefix, e)

                # ORDER MATTERS. This block used to shut the pool down and set
                try:
                    self._scheduler.shutdown()
                except Exception as e:
                    logger.debug('%s scheduler shutdown error: %s', log_prefix, e)

                _still = 0
                try:
                    _still = self._scheduler.running_count
                except Exception as e:
                    logger.debug('%s running_count probe failed: %s', log_prefix, e)
                if _still:
                    # Only reachable when shutdown's bounded wait expired on a
                    # wedged tool thread. Say so loudly rather than silently
                    # publishing "settled" over live work.
                    logger.warning(
                        '%s marking terminated with %d agent(s) still in '
                        'flight (wedged past the shutdown wait) — beacon: %s',
                        log_prefix, _still, self._beacon.describe())

                # ── Verdict propagation (measured smoke test, swarm 797036b8):
                try:
                    for _aid, _silent, _note in self._beacon.stalled_agents():
                        self._stalled_agents[_aid] = {
                            'silent_seconds': round(_silent),
                            'note': _note,
                        }
                    if self._stalled_agents:
                        logger.info(
                            '%s stall verdict recorded for %d agent(s): %s',
                            log_prefix, len(self._stalled_agents),
                            {k: v['silent_seconds']
                             for k, v in self._stalled_agents.items()})
                except Exception as e:
                    logger.warning('%s stalled-agents harvest failed: %s',
                                   log_prefix, e)

                with self._lock:
                    n = len(self._results)
                    failed = sum(1 for _, r in self._results
                                 if r.status == SubAgentStatus.FAILED.value)
                    total_tokens = sum(r.total_tokens for _, r in self._results)
                    spec_ids = [spec.id for spec in self.specs]
                    result_statuses = {sid: pair[1].status for sid, pair in self._results_by_id.items()}
                    stalled_ids = list(self._stalled_agents.keys())
                computed = _snap_rust(
                    "compute_driver_outcome",
                    spec_ids=spec_ids,
                    result_statuses=result_statuses,
                    stalled_ids=stalled_ids,
                    total_results=n,
                    failed_results=failed,
                    total_tokens=total_tokens,
                    driver_error=self._driver_error,
                    stop_stalled=bool(self._stop_stalled),
                    aborted=bool(self._aborted),
                    restart_suspended=bool(self._restart_suspended),
                )
                outcome = computed["outcome"]
                outcomes = computed["outcomeCounts"]
                reasons = computed["reasonCodes"]
                elapsed = time.time() - t0
                from lib.log import log_event
                import logging
                log_event(
                    logger, logging.INFO, 'swarm.driver_done',
                    '%s Driver done — outcome=%s outcomes=%s tokens=%d elapsed=%.1fs',
                    log_prefix, outcome, outcomes, total_tokens, elapsed,
                    outcome=outcome, outcome_counts=outcomes,
                    reason_codes=reasons, task_id=self.task_id,
                    total_tokens=total_tokens, elapsed_seconds=round(elapsed, 1))

                if self.on_progress:
                    try:
                        if self._driver_error:
                            self.on_progress({
                                'type': 'swarm_phase', 'phase': 'error',
                                'error': self._driver_error,
                                'content': f'❌ Swarm driver error: {self._driver_error}',
                            })
                        self.on_progress(computed["progressEvent"])
                    except Exception as _progress_error:
                        logger.warning(
                            '%s terminal progress callback failed: %s',
                            log_prefix, _progress_error, exc_info=True,
                        )

                # Observable termination is published only after the terminal
                # wire frames. Callers that see ``is_terminated`` can now rely
                # on error/complete delivery having been attempted already.
                self._terminated = True
                self._terminated_event.set()
                self._completion_event.set()
                # Unstarted specs of a stopped session never settle; no worker
                # can attach any more, so their wave owners detach now.
                for spec in list(self.specs):
                    release_assignment_owner(spec)

                # Mark the durable session row terminated so startup
                # rehydration won't try to resume a swarm that has finished.
                # Undelivered results remain eligible for inbox recovery.
                try:
                    from lib.swarm import persistence
                    if not self._restart_suspended:
                        persistence.mark_session_terminated(self.inbox_key, run_id=self.task_id,
                            checkpoint_writer_epoch=self._checkpoint_writer_epoch)
                except Exception as _pe:
                    logger.debug('%s mark_session_terminated failed: %s',
                                 log_prefix, _pe)

                # ── Final durable snapshot (settled=True) ──
                try:
                    self._persist_agent_snapshot(force=True)
                except Exception as _se:
                    logger.debug('%s final snapshot persist failed: %s',
                                 log_prefix, _se)

                # ── Settle hook: may auto-continue the main agent ──
                if self.on_settled and not self._restart_suspended:
                    try:
                        self.on_settled()
                    except Exception as e:
                        logger.error('%s on_settled hook failed: %s',
                                     log_prefix, e, exc_info=True)

        self._driver_thread = threading.Thread(
            target=_driver, name=f'swarm-driver-{self.task_id}', daemon=True,
        )
        try:
            self._driver_thread.start()
        except Exception:
            self._driver_thread = None
            raise

    # ── Rehydration entry point (startup resume) ─────

    def rehydrate_in_background(self, persisted_agents: list[dict], *,
                                resume_parent_stop: bool = False, before_enqueue=None) -> None:
        """Resume a swarm from persisted per-agent checkpoints after a restart."""
        if self._scheduler is not None:
            logger.warning('[Master:%s] rehydrate called after start — ignoring',
                           self.task_id)
            return

        by_id = {a['agent_id']: a for a in (persisted_agents or [])}
        spec_by_id = {s.id: s for s in self.specs}

        from lib.swarm.restart_recovery import (
            checkpoint_recovery_error, surviving_command_error)
        surviving_errors: dict[str, str] = {}
        for spec in self.specs:
            a = by_id.get(spec.id)
            if a is None:
                continue
            status = a.get('status') or 'unknown'
            if (resume_parent_stop and status == 'cancelled'
                    and (a.get('result') or {}).get('recovery_reason') == 'parent_stop'
                    and not spec.retained_agent_id):
                status = 'running'
            if status in ('pending', 'running', 'retrying') and not checkpoint_recovery_error(a):
                err = surviving_command_error(a, conv_id=self.conv_id)
                if err:
                    surviving_errors[spec.id] = err

        plan = _snap_rust(
            "plan_rehydrate_agents",
            specs=[
                {
                    "id": s.id,
                    "depends_on": list(s.depends_on or []),
                    "retained_agent_id": s.retained_agent_id or "",
                }
                for s in self.specs
            ],
            persisted_agents=list(persisted_agents or []),
            resume_parent_stop=bool(resume_parent_stop),
            surviving_errors=surviving_errors,
        )
        for bad in plan["invalid_rounds"]:
            logger.warning('[Master:%s] invalid persisted rounds_used '
                           'for agent %s: %r; resuming from round 0',
                           self.task_id, bad["spec_id"], bad["raw"])

        restored_updates = []
        blocked_checkpoints = []
        preloaded = 0

        for item in plan["preloaded"]:
            spec = spec_by_id[item["spec_id"]]
            result = self._result_from_dict(item["result"])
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

        resume_specs: list[SubTaskSpec] = []
        for item in plan["resume"]:
            spec = spec_by_id[item["spec_id"]]
            if not item["fresh"]:
                if item["settled_interrupted"]:
                    logger.info('[Master:%s] Rehydrate — agent %s resumes after an '
                                'interrupted tool round (recovery_reason=%s)',
                                self.task_id, spec.id, item["recovery_reason"] or 'unknown')
                self._resume_results[spec.id] = dict(item["result"] or {})
                if item["messages"]:
                    self._resume_messages[spec.id] = item["messages"]
                self._resume_rounds[spec.id] = int(item["rounds_used"] or 0)
            resume_specs.append(spec)

        for item in plan["blocked_checkpoints"]:
            spec = spec_by_id[item["spec_id"]]
            result = self._result_from_dict(item["result"])
            if item["partial_output"]:
                self._recovered_partial_outputs[spec.id] = item["partial_output"]
            with self._lock:
                self._results.append((spec, result))
                self._results_by_id[spec.id] = (spec, result)
                if item["delivered"]:
                    self._delivered_result_ids.add(spec.id)
            blocked_checkpoints.append((spec, result, item["messages"], int(item["rounds_used"] or 0)))
            preloaded += 1
            if item["needs_update"]:
                restored_updates.append((spec, result))

        if self._aborted:
            self._terminated = True
            self._terminated_event.set()
            return
        self._scheduler = self._build_scheduler()
        # Only safe descendants reach admission. Retained terminal outcomes
        # still satisfy the resumed DAG and provide its dependency inputs.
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
                logger.warning('[Master:%s] rehydrate add_specs cycle: %s',
                               self.task_id, e)
        elif before_enqueue is not None:
            before_enqueue([])

        # Keep preparation side-effect free until scheduler handoff succeeds.
        # Never-started blocked descendants have no worker to save their result.
        from lib.swarm.persistence import save_agent
        for spec, result, messages, rounds_used in blocked_checkpoints:
            save_agent(self.inbox_key, spec.id, role=spec.role,
                       objective=spec.objective, status=result.status,
                       messages=messages, result=result.to_dict(),
                       rounds_used=rounds_used, run_id=self.task_id,
                       checkpoint_writer_epoch=self._checkpoint_writer_epoch)
        for spec, result in restored_updates:
            self._reenqueue_swarm_update(spec, result)
        logger.info('[Master:%s] Rehydrate — preloaded=%d (re-enqueued=%d) resume=%d',
                    self.task_id, preloaded, len(restored_updates), len(resume_specs))

        if self.on_progress:
            self.on_progress({
                'type': 'swarm_phase', 'phase': 'spawning',
                'content': (f'♻️ Resumed swarm after restart — '
                            f'{len(resume_specs)} agent(s) continuing, '
                            f'{preloaded} checkpoint(s) restored'),
                'agents': [
                    {'agentId': s.id, 'role': s.role, 'objective': s.objective,
                     'model': self._resolve_spec_model(s),
                     'depends_on': list(s.depends_on or [])}
                    for s in resume_specs
                ],
            })

        # Even with zero resume_specs we still start the driver: it fires the
        # terminal swarm_phase:complete + on_settled (auto-continue) so the
        # re-enqueued <swarm-update>s get delivered.
        self._start_driver()

    def _result_from_dict(self, d: dict) -> SubAgentResult:
        """Reconstruct a SubAgentResult from a persisted to_dict() payload."""
        r = SubAgentResult(status='unknown')
        d = d if isinstance(d, dict) else {}
        for k in r.__dataclass_fields__:
            if k in d:
                try:
                    setattr(r, k, d[k])
                except Exception as e:
                    logger.debug('[Master:%s] result field %s restore failed: %s',
                                 self.task_id, k, e)
        if not r.status:
            r.status = 'unknown'
        return r

    def _reenqueue_swarm_update(self, spec: SubTaskSpec,
                                result: SubAgentResult) -> None:
        """Re-push an undelivered completed result to the model inbox."""
        try:
            output_file = (os.path.join(self.output_dir, f'{spec.id}.log')
                           if self.output_dir else '')
            payload = format_swarm_update(
                agent_id=spec.id, swarm_run_id=self.task_id,
                role=spec.role, status=result.status,
                elapsed_seconds=result.elapsed_seconds, tokens=result.total_tokens,
                result=result.final_answer or '', output_file=output_file,
                error=(result.error_message if result.status != SubAgentStatus.COMPLETED.value
                       else result.contract_error),
            )
            with self._lock:
                if spec.id not in self._delivered_result_ids:
                    inbox_enqueue(self.inbox_key, payload, priority='later',
                                  mode='swarm-update', agent_id=spec.id,
                                  extra={'status': result.status, 'swarm_run_id': self.task_id,
                                         'checkpoint_writer_epoch': self._checkpoint_writer_epoch})
        except Exception as e:
            logger.warning('[Master:%s] re-enqueue swarm-update for %s failed: %s',
                           self.task_id, spec.id, e)

    # ── await_agents (blocking) ──────────────────────

    def mark_results_delivered(
        self,
        agent_ids: Iterable[str] | str | None,
    ) -> None:
        """Record results already projected to the parent model."""
        values = (agent_ids,) if isinstance(agent_ids, str) else (agent_ids or ())
        wanted = {str(agent_id) for agent_id in values if agent_id}
        if not wanted:
            return
        with self._lock:
            self._delivered_result_ids.update(
                wanted.intersection(self._results_by_id))

    def restore_unconsumed_results(self, agent_ids) -> None:
        """Release live presentation reservations after an interrupted parent call."""
        with self._lock:
            self._delivered_result_ids.difference_update(agent_ids)

    # ── Durable run results ────────────────────────────────

    def _record_run_result(self, spec: SubTaskSpec, result: SubAgentResult) -> bool:
        """Record one settled outcome under this run; True once durable."""
        if (self._parent_task_proxy.get('_transientRuntime')
                or self._parent_task_proxy.get('_invocationStorageFree')):
            return True
        from lib.swarm import persistence
        try:
            recorded = persistence.save_run_result(
                owner_id=self.user_id,
                tenant_id=self._parent_task_proxy.get('_tenant_id'),
                conversation_id=self.conv_id or '',
                swarm_key=self.inbox_key,
                swarm_run_id=self.task_id,
                agent_id=spec.id,
                role=spec.role,
                objective=spec.objective,
                status=result.status,
                result=result.to_dict(),
                checkpoint_writer_epoch=self._checkpoint_writer_epoch,
            )
        except Exception:
            # Completion must proceed; teardown retries before any deletion.
            logger.error('[Master:%s] run result for agent %s not recorded',
                         self.task_id, spec.id, exc_info=True)
            return False
        if recorded:
            with self._lock:
                self._recorded_result_ids.add(spec.id)
        return recorded

    def record_run_results(self) -> bool:
        """Record every settled result not yet durable; True when all are."""
        with self._lock:
            unrecorded = [entry for agent_id, entry in self._results_by_id.items()
                          if agent_id not in self._recorded_result_ids]
        outcomes = [self._record_run_result(spec, result)
                    for spec, result in unrecorded]
        return all(outcomes)

    def await_agents(self, *,
                     ids: list[str] | None = None,
                     mode: str = 'any',
                     timeout_seconds: float = 60.0,
                     abort_check: Callable | None = None,
                     pending_input_check: Callable[[], bool] | None = None,
                     delivery_ack: Callable | None = None) -> dict:
        """Block until completion, timeout, cancellation, or pending input."""
        deadline = time.monotonic() + max(0.0, timeout_seconds)
        timed_out = False

        with self._lock:
            done_ids = set(self._results_by_id.keys())
            delivered_ids = set(self._delivered_result_ids)
            known_ids = {str(s.id) for s in self.specs}

        planned = _snap_rust(
            "plan_await_state",
            ids=[str(x) for x in ids] if ids else None,
            mode=str(mode or 'any'),
            known_ids=list(known_ids),
            done_ids=list(done_ids),
            delivered_ids=list(delivered_ids),
        )
        mode = planned["mode"]
        requested = set(planned["requested"])
        already_done = set(planned["already_done"])
        to_wait = set(planned["to_wait"])
        unknown = set(planned["unknown"])

        # Critical trace: WHAT this await is blocking on, plus a snapshot of
        logger.info(
            '[Master:%s] await_agents ENTER mode=%s timeout=%.0fs ids=%s — '
            'to_wait=%s already_done=%s unknown=%s '
            '(snapshot: done=%d delivered=%d known=%d, hard_cap=%ss)',
            self.task_id, mode, timeout_seconds,
            (sorted(str(x) for x in ids) if ids else 'ALL'),
            sorted(to_wait), sorted(already_done), sorted(unknown),
            len(done_ids), len(delivered_ids), len(known_ids),
            int(timeout_seconds))

        # Cancellation outranks cached timeout and already-done shortcuts.
        if self._aborted or self.abort_check() or (abort_check and abort_check()):
            self.abort()
            response = self._build_await_response(
                delivery_ack=delivery_ack,
                completed_ids=sorted(already_done),
                still_running=sorted(to_wait), unknown=sorted(unknown),
                mode=mode, timed_out=False,
                note='Swarm cancellation requested; not waiting for worker drain.',
                awaited_ids=sorted(requested))
            response['cancelled'] = True
            return response

        def yield_for_pending_input() -> dict | None:
            if not to_wait or pending_input_check is None or not pending_input_check():
                return None
            # Stop may have arrived while the external predicate ran.
            if self._aborted or self.abort_check() or (abort_check and abort_check()):
                self.abort()
                return None
            with self._lock:
                remaining_ids = to_wait - self._results_by_id.keys()
            if not remaining_ids:
                return None
            return {
                'completed': [], 'still_running': sorted(remaining_ids),
                'unknown': sorted(unknown), 'mode': mode, 'timed_out': False,
                'yield_reason': 'pending_input',
                'note': ('Pending input is ready for the normal tool boundary. '
                         'Agents continue running; no agent results were consumed. '
                         'Process that input before waiting again.'),
            }

        yielded = yield_for_pending_input()
        if yielded is not None:
            return yielded
        if self._aborted:
            response = self._build_await_response(
                delivery_ack=delivery_ack,
                completed_ids=[], still_running=sorted(to_wait),
                unknown=sorted(unknown), mode=mode, timed_out=False,
                note='Swarm cancellation requested; not waiting for worker drain.',
                awaited_ids=sorted(requested))
            response['cancelled'] = True
            return response

        if not to_wait:
            if not ids:
                with self._lock:
                    completed = set(self._results_by_id) - self._delivered_result_ids
            else:
                completed = already_done
            note = _snap_rust(
                "build_await_nothing_to_wait_note",
                completed_count=len(completed),
                has_ids=bool(ids),
                has_done=bool(done_ids),
                unknown=sorted(unknown),
            )
            return self._build_await_response(
                delivery_ack=delivery_ack,
                completed_ids=sorted(completed),
                still_running=[],
                unknown=sorted(unknown),
                mode=mode,
                timed_out=False,
                note=note,
                awaited_ids=sorted(requested),
            )

        # A repeated wait after a timeout blocks again: waiting costs no model
        swarm_terminated = False
        while True:

            if self._aborted or self.abort_check() or (abort_check and abort_check()):
                self.abort()
                break
            with self._lock:
                done_now = set(self._results_by_id.keys())
                if mode == 'any' and (already_done or (to_wait & done_now)):
                    break
                if mode == 'all' and to_wait.issubset(done_now):
                    break
                if self._terminated:
                    swarm_terminated = True
                    break

            yielded = yield_for_pending_input()
            if yielded is not None:
                return yielded
            if self._aborted:
                break

            remaining = deadline - time.monotonic()
            if remaining <= 0:
                timed_out = True
                break

            # Level-check input every existing bounded wait slice: arrivals
            # do not need an edge notification and cannot be lost on clear.
            self._completion_event.wait(timeout=min(remaining, 0.1))
            self._completion_event.clear()

        # Build response — include both already_done (from before the wait)
        # and any of to_wait that finished during the wait.
        with self._lock:
            done_now = set(self._results_by_id.keys())
            delivered_now = set(self._delivered_result_ids)
        completed_set = (already_done | (to_wait & done_now))
        if not ids:
            completed_set -= delivered_now
        still_running = sorted(to_wait - done_now)
        terminated_note = ('Swarm cancellation requested; not waiting for worker drain.'
                           if self._aborted else '')
        # On a plain wall-clock timeout, leave the note empty so
        if swarm_terminated and still_running:
            logger.info(
                '[Master:%s] await_agents BREAK-ON-TERMINATED mode=%s — swarm '
                'driver exited; %d stranded id(s) will never complete: %s',
                self.task_id, mode, len(still_running), still_running)
            terminated_note = _snap_rust(
                "build_await_terminated_note",
                completed_count=len(completed_set),
                still_running=still_running,
            )
        response = self._build_await_response(
                delivery_ack=delivery_ack,
            completed_ids=sorted(completed_set),
            still_running=still_running,
            unknown=sorted(unknown),
            mode=mode,
            timed_out=timed_out,
            note=terminated_note,
            awaited_ids=sorted(requested),
        )

        if self._aborted:
            response['cancelled'] = True
        return response

    def _build_await_response(self, *, completed_ids: list[str],
                               still_running: list[str],
                               unknown: list[str],
                               mode: str, timed_out: bool, note: str,
                               awaited_ids: list[str] | None = None,
                               delivery_ack: Callable | None = None) -> dict:
        """Materialize completed payloads from ``_results_by_id``."""
        completed_payloads: list[dict] = []
        with self._lock:
            done_now = set(self._results_by_id.keys())
            roster = [
                {
                    'agent_id': str(spec.id),
                    'role':     spec.role,
                    'status':   (self._results_by_id[str(spec.id)][1].status
                                 if str(spec.id) in done_now else 'running'),
                }
                for spec in self.specs
            ]
            for sid in completed_ids:
                pair = self._results_by_id.get(sid)
                if not pair:
                    continue
                spec, result = pair
                completed_payloads.append({
                    'agent_id':     sid,
                    'role':         spec.role,
                    # No objective echo: the caller wrote it, and the swarm
                    # panel falls back to the spawn handle's full copy when a
                    # result payload omits its own (res.objective || spawn).
                    'status':       result.status,
                    'elapsed':      round(result.elapsed_seconds, 1),
                    'tokens':       result.total_tokens,
                    # Full final answer — the caller blocked on exactly this
                    # result; truncating it would force a get_agent_result
                    # round trip.
                    **_result_output_fields(result, answer_key='result'),
                    **({'partial_output': self._recovered_partial_outputs[sid]}
                       if sid in self._recovered_partial_outputs else {}),
                    'error':        result.error_message
                                    if result.status != SubAgentStatus.COMPLETED.value else '',
                })
        out = _snap_rust(
            "build_await_response",
            roster=roster,
            completed_payloads=completed_payloads,
            completed_ids=list(completed_ids),
            still_running=list(still_running),
            unknown=list(unknown or []),
            mode=str(mode),
            timed_out=bool(timed_out),
            note=str(note or ""),
            awaited_ids=list(awaited_ids) if awaited_ids is not None else None,
            poll_wait_cap_s=int(POLL_WAIT_CAP_S),
        )
        completed_payloads = out["completed"]

        if timed_out:
            with self._lock:
                stuck_states = [
                    {
                        "id": sid,
                        "rounds": getattr(getattr(self._agents.get(sid), 'result', None), 'rounds_used', 0) if self._agents.get(sid) else 0,
                        "model": getattr(self._agents.get(sid), 'model', '') if self._agents.get(sid) else '',
                    }
                    for sid in still_running
                ]
            diag = _snap_rust("build_await_timeout_diagnosis", still_running_states=stuck_states)
            logger.warning(
                '[Master:%s] await_agents TIMEOUT mode=%s — satisfied=%d/%d, '
                'still_running=%s. Agents are NOT cancelled; they keep running '
                'and will emit <swarm-update> later. If their runtime exceeds '
                'the per-call cap, mode=all REPEATEDLY times out — prefer '
                "mode='any' or await specific ids.",
                self.task_id, mode, len(completed_payloads),
                len(completed_payloads) + len(still_running),
                still_running or 'none')
            if diag["stuck_detail"]:
                logger.warning(
                    '[Master:%s] await_agents TIMEOUT stuck-agent state: %s (%s)',
                    self.task_id, '; '.join(diag["stuck_detail"]),
                    '; '.join(diag["diagnosis"]))
        else:
            logger.info(
                '[Master:%s] await_agents EXIT mode=%s satisfied — completed=%s '
                'still_running=%s',
                self.task_id, mode,
                [p['agent_id'] for p in completed_payloads] or 'none',
                still_running or 'none')

        # ── De-dup channel: the agents we just returned synchronously must
        if completed_payloads:
            _delivered_ids = [p['agent_id'] for p in completed_payloads]
            if delivery_ack is not None:
                delivery_ack(completed_payloads)
            self.mark_results_delivered(_delivered_ids)
            try:
                inbox_consume(self.inbox_key, _delivered_ids)
            except Exception as e:
                logger.warning('[Master:%s] inbox consume after await failed: %s',
                               self.task_id, e)
            # Persist the delivered flag so a restart doesn't re-notify these.
            try:
                from lib.swarm import persistence
                if delivery_ack is None:
                    persistence.mark_delivered(self.inbox_key, _delivered_ids, task_id=self.task_id,
                        checkpoint_writer_epoch=self._checkpoint_writer_epoch)
            except Exception as e:
                logger.debug('[Master:%s] mark_delivered after await failed: %s',
                             self.task_id, e)
        return out

    # ── get_agent_result ──────────────────────────────

    def get_agent_result(self, agent_id: str, *, delivery_ack: Callable | None = None) -> dict:
        """Return the full result for *agent_id*, or a status notice (Rust-backed)."""
        with self._lock:
            if agent_id in self._results_by_id:
                spec, result = self._results_by_id[agent_id]
                payload = _snap_rust(
                    "build_get_agent_result_response",
                    agent_id=agent_id,
                    found_entry={
                        "role": spec.role,
                        "status": result.status,
                        "error_message": result.error_message or "",
                        "final_answer": result.final_answer or "",
                        "contract_error": result.contract_error or "",
                        "elapsed_seconds": result.elapsed_seconds,
                        "total_tokens": result.total_tokens,
                        "tool_calls_made": result.tool_calls_made,
                        "rounds_used": result.rounds_used,
                        "recovered_partial_output": self._recovered_partial_outputs.get(agent_id, ""),
                    },
                    is_running=False,
                    is_pending=False,
                    poll_wait_cap_s=int(POLL_WAIT_CAP_S),
                )
                if delivery_ack is not None:
                    delivery_ack([payload])
                self._delivered_result_ids.add(agent_id)
                try:
                    inbox_consume(self.inbox_key, [agent_id])
                except Exception as e:
                    logger.warning('[Master:%s] inbox consume after get_agent_result '
                                   'failed: %s', self.task_id, e)
                try:
                    from lib.swarm import persistence
                    if delivery_ack is None:
                        persistence.mark_delivered(self.inbox_key, [agent_id], task_id=self.task_id,
                            checkpoint_writer_epoch=self._checkpoint_writer_epoch)
                except Exception as e:
                    logger.debug('[Master:%s] mark_delivered after get_agent_result '
                                 'failed: %s', self.task_id, e)
                return payload
            running_ids = (set(self._scheduler._running.keys())
                           if self._scheduler else set())
            pending_ids = ({s.id for s in self._scheduler._pending.values()}
                           if self._scheduler else set())

        return _snap_rust(
            "build_get_agent_result_response",
            agent_id=agent_id,
            found_entry=None,
            is_running=agent_id in running_ids,
            is_pending=agent_id in pending_ids,
            poll_wait_cap_s=int(POLL_WAIT_CAP_S),
        )

    # ── Spec tracking for followup spawns ──────────────

    def register_followup_specs(self, specs: list[SubTaskSpec], *,
                                parent_turn_id: str = '') -> None:
        """Add specs accepted by a followup ``spawn_agents`` call."""
        if not specs:
            return
        with self._lock:
            if parent_turn_id:
                self._snapshot_turn_ids.add(parent_turn_id)
            existing_ids = {s.id for s in self.specs}
            for s in specs:
                if s.id not in existing_ids:
                    self.specs.append(s)

    # ── Status / artifacts / abort (kept for /api/v1/swarm/status route) ──

    def _deliver_stall_verdicts(self) -> None:
        """Stop each stalled running child with the shared typed stall verdict."""
        from lib.tasks_pkg.invocation import stop_stalled_invocation
        for agent_id, silent, _note in self._beacon.stalled_agents():
            child = getattr(self._agents.get(agent_id), '_child', None)
            if isinstance(child, dict) and child.get('status') in ('pending', 'running'):
                stop_stalled_invocation(child, silent_seconds=silent,
                                        stall_timeout=self._beacon.stall_timeout)

    def _unsettled_status(self, agent_id: str, started_at: dict, terminated: bool) -> str:
        """One projection for uncommitted attempts, including stranded children (Rust-backed)."""
        return _snap_rust(
            "unsettled_status",
            agent_id=agent_id,
            started_ids=list(started_at.keys()),
            terminated=bool(terminated),
            restart_suspended=bool(self.is_restart_suspended),
            aborted=bool(getattr(self, '_aborted', False)),
            stalled_ids=list((getattr(self, '_stalled_agents', None) or {}).keys()),
        )

    @staticmethod
    def _pending_status_fields(spec: SubTaskSpec, status: str, results: dict) -> dict:
        """Explain non-admission from existing dependency/result authority (Rust-backed)."""
        return _snap_rust(
            "pending_status_fields",
            depends_on=list(spec.depends_on or []),
            status=str(status or ""),
            result_ids=list(results.keys()),
        )

    def get_status(self, *, include_tool_timeline: bool = False) -> dict:
        """Summary status; dedicated panel recovery may request bounded tool evidence (Rust-backed)."""
        with self._lock:
            started_at = (self._scheduler.started_at_map()
                          if self._scheduler else {})
            spec_rows = [
                {
                    "id": spec.id,
                    "role": spec.role,
                    "model": self._resolve_spec_model(spec),
                    "objective": spec.objective,
                    "required_for_completion": spec.required_for_completion,
                    "depends_on": list(spec.depends_on or []),
                }
                for spec in self.specs
            ]
            results_wire = {}
            live_wire = {}
            for spec in self.specs:
                agent = self._agents.get(spec.id)
                pair = self._results_by_id.get(spec.id)
                if pair:
                    _, result = pair
                    entry = {
                        "status": result.status,
                        "rounds_used": result.rounds_used,
                        "error_message": result.error_message or "",
                    }
                    if include_tool_timeline:
                        log = getattr(result, 'tool_log', None) or []
                        entry["tool_log_total"] = len(log)
                        entry["tool_log"] = [dict(e) for e in log[-_SNAPSHOT_TOOLCALLS_CAP:]]
                    results_wire[spec.id] = entry
                else:
                    ag_res = getattr(agent, 'result', None) if agent else None
                    entry = {"rounds_used": ag_res.rounds_used if ag_res else 0}
                    if include_tool_timeline and ag_res is not None:
                        log = getattr(ag_res, 'tool_log', None) or []
                        lock = getattr(agent, '_tool_log_lock', None)
                        if lock is not None:
                            with lock:
                                entry["tool_log_total"] = len(log)
                                entry["tool_log"] = [dict(e) for e in log[-_SNAPSHOT_TOOLCALLS_CAP:]]
                        else:
                            entry["tool_log_total"] = len(log)
                            entry["tool_log"] = [dict(e) for e in log[-_SNAPSHOT_TOOLCALLS_CAP:]]
                    live_wire[spec.id] = entry
            started_at_ms = {sid: _epoch_ms(ts) for sid, ts in started_at.items()}
            return _snap_rust(
                "build_master_status",
                specs=spec_rows,
                results_by_id=results_wire,
                live_agents=live_wire,
                started_at_ms=started_at_ms,
                stalled_ids=list((getattr(self, '_stalled_agents', None) or {}).keys()),
                terminated=bool(self._terminated),
                restart_suspended=bool(self.is_restart_suspended),
                aborted=bool(getattr(self, '_aborted', False)),
                include_tool_timeline=bool(include_tool_timeline),
                cap=int(_SNAPSHOT_TOOLCALLS_CAP),
            )


    def suspend_after_handoff_refusal(self) -> None:
        """Retain the recovery cut without revoking already admitted peers."""
        with self._lock:
            if not self._aborted:
                self._restart_suspended = True
        self._completion_event.set()
        if self._scheduler is not None:
            self._scheduler.cancel_pending()

    def suspend_for_restart(self) -> None:
        """Stop scheduling while leaving durable unfinished work resumable."""
        with self._lock:
            parent = self._parent_task_proxy
            if (self._aborted or self._terminated
                    or (parent.get('aborted')
                        and parent.get('_abort_reason') != 'server_shutdown')):
                return
            self._restart_suspended = True
            parent['aborted'] = True
            parent['_abort_reason'] = 'server_shutdown'
            # Mark the session budget root terminal so no new child attaches
            # and in-flight admission is fenced after the restart suspend.
            parent['status'] = 'aborted'
            self._fence_wave_owners()
            for agent in self._agents.values():
                child = getattr(agent, '_child', None)
                if child is not None and not child.get('aborted'):
                    child['aborted'] = True
                    child['_abort_reason'] = 'server_shutdown'
            self._aborted = True
        self._completion_event.set()
        # Scheduler synthesizes cancellations for unstarted specs. Their
        # durable status remains running until an accepted Continue owns them.
        if self._scheduler is not None:
            self._scheduler.cancel_pending()

    def abort(self) -> None:
        """Signal running workers and wake waiters without waiting for pool drain."""
        with self._lock:
            self._restart_suspended = False
            self._aborted = True
            self._parent_task_proxy['aborted'] = True
            self._parent_task_proxy['_abort_reason'] = 'user_abort'
            # Flip the session budget root terminal so the shared account
            # refuses every further admission/attachment for this swarm.
            self._parent_task_proxy['status'] = 'aborted'
            self._fence_wave_owners()
            agents = list(self._agents.values())
            for spec_id, agent in self._agents.items():
                if (spec_id not in self._results_by_id
                        and not getattr(agent, '_swarm_individually_stopped', False)):
                    agent._swarm_parent_stopped = True
                if getattr(agent, '_child', None) is not None:
                    agent._child['aborted'] = True
                    agent._child['_abort_reason'] = 'user_abort'

        for agent in agents:
            if getattr(agent, '_child', None) is not None:
                agent.request_abort()
        self._completion_event.set()
        if self._scheduler is not None:
            self._scheduler.cancel_pending()

    def kill_agent(self, agent_id: str) -> bool:
        """Abort ONE running agent via the unified ``kill`` tool."""
        with self._lock:
            agent = self._agents.get(str(agent_id))
            if agent is not None:
                agent._swarm_individually_stopped = True
                agent._swarm_parent_stopped = False
        if agent is None:
            return False
        return agent.request_abort()

    def cancel_pending_agent(self, agent_id: str) -> bool:
        """Cancel ONE agent that has not started, via the unified ``kill`` tool."""
        if self._scheduler is None:
            return False
        return self._scheduler.cancel_pending_spec(str(agent_id))

    def _fence_wave_owners(self) -> None:
        """Refuse further worker attachment under follow-up wave owners. Caller holds _lock."""
        for spec in self.specs:
            owner = spec.retained_assignment_owner
            if owner is not None:
                owner['aborted'] = True
                owner['status'] = 'aborted'

    # ── Diagnostics ───────────────────────────────────

    def wait_covers_pending_delivery(self, ids: tuple[str, ...]) -> bool:
        """Only an exact wait for the outstanding required batch can detach."""
        with self._lock:
            return (bool(ids and self.on_settled)
                    and not (self._terminated or self._aborted or self._restart_suspended
                             or self._stop_stalled)
                    and set(ids) == {spec.id for spec in self.specs
                                    if spec.required_for_completion and spec.id not in self._results_by_id})

    @property
    def delivery_dependencies_settled(self) -> bool:
        """Required specs have real terminal receipts; optional work may remain."""
        with self._lock:
            required = [spec.id for spec in self.specs if spec.required_for_completion]
            return bool(required) and all(agent_id in self._results_by_id for agent_id in required)

    @property
    def is_terminated(self) -> bool:
        return self._terminated

    @property
    def has_live_work(self) -> bool:
        scheduler = self._scheduler
        return self.has_live_driver or (scheduler is not None and scheduler.running_count > 0)

    @property
    def has_live_driver(self) -> bool:
        """True until the driver exits, including its settlement callbacks."""
        driver = self._driver_thread
        return driver is not None and driver.is_alive()

    def holds_parent(self, task_id: str) -> bool:
        """True while running or future work of this session is born under ``task_id``."""
        with self._lock:
            if not self.has_live_work:
                return False
            if self._parent_task_proxy.get('id') == task_id:
                return True
            return any((spec.retained_execution_context or {}).get('parent_task_id') == task_id
                       for spec in self.specs)

    def finish_failed_activation(self) -> None:
        """Release detached claim waiters after driverless recovery cleanup."""
        if self._driver_thread is None:
            self._terminated = True
            self._terminated_event.set()

    @property
    def is_draining_handoff(self) -> bool:
        return self._restart_suspended and self.has_live_work

    def wait_terminated(self) -> None:
        """Block through driver finalization or drained, driverless activation failure."""
        self._terminated_event.wait()
        if self._driver_thread is not None:
            self._driver_thread.join()
        if self._scheduler is not None:
            self._scheduler.wait_for_worker_quiescence()

    @property
    def progress_beacon(self) -> ProgressBeacon:
        """The shared liveness record — read by ``_session_is_producing``."""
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
