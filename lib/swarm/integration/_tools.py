"""lib/swarm/integration/_tools.py — swarm tool dispatch + handlers."""

from __future__ import annotations

import copy
import json
import uuid
from collections.abc import Callable

from typing import Any
from lib import agent_inbox
from lib.identity import tenant_scope
from lib.log import get_logger
from lib.swarm.integration._config import (
    AWAIT_AGENTS_HARD_CAP_SEC,
    _persist_config,
    swarm_key_for,
)
from lib.swarm.integration._logs import _resolve_output_dir
from lib.tools.poll import POLL_WAIT_CAP_S
from lib.swarm.integration._recovery import recover_agent_result, recover_run_result
from lib.swarm.integration._state import (
    _cleanup_stale_sessions,
    _get_session,
    _remove_session,
    _sessions_lock,
    _set_session,
    SwarmSessionConflict,
    add_session_alias,
    reconcile_unenqueued_run,
    retire_previous_run_rows,
)
from lib.swarm.master import MasterOrchestrator
from lib.swarm.planner import AgentDependencyCycleError
from lib.swarm.protocol import SubTaskSpec
from lib.swarm.resource_policy import (
    swarm_max_parallel,
    swarm_max_retries,
)
from lib.swarm.spawn_contracts import (
    SpawnContractError, expand_agent_templates, validate_output_schema,
)
from lib.tasks_pkg.manager import task_user_id
from lib.tools.result_envelope import ToolResultErrorV2

logger = get_logger(__name__)


# ═══════════════════════════════════════════════════════════
#  Typed error results
# ═══════════════════════════════════════════════════════════

from lib.swarm._rust_bridge import op as _rust_op

_exec_rust = _rust_op("execution")
_msgs_rust = _rust_op("messages")


def _swarm_tool_error(code: str, *, retryable: bool, message: str = '',
                      next_action: str = '', **context: Any) -> str:
    """Serialize one swarm failure in the typed-error shape (Rust-backed)."""
    return _exec_rust(
        "swarm_tool_error",
        code=str(code or 'swarm_error'),
        retryable=bool(retryable),
        message=str(message or ''),
        next_action=str(next_action or ''),
        context=dict(context),
    )


def _idle_coordinator_controls(task: dict) -> list[str]:
    from lib.tools.contracts import tool_schema_name
    return sorted(
        {tool_schema_name(tool) for tool in (task or {}).get('_executable_tool_catalog') or ()}
        & {'poll', 'kill'}
    )


def _message_recovery_action(fn_name: str, fn_args: dict, task: dict, *,
                             code: str, submission_state: str) -> str:
    """Project recovery from evidence first (Rust-backed)."""
    from lib.swarm.team_messages import is_team_worker
    return _msgs_rust(
        "message_recovery_action",
        fn_name=fn_name,
        fn_args=fn_args if isinstance(fn_args, dict) else {},
        is_worker=bool(is_team_worker(task)),
        code=str(code or ''),
        submission_state=str(submission_state or ''),
        controls=_idle_coordinator_controls(task),
    )


def _idle_coordinator_action(task: dict) -> str:
    return _msgs_rust("idle_coordinator_action", controls=_idle_coordinator_controls(task))


def _uncertain_launch_error(error: Exception, session: MasterOrchestrator,
                           specs: list[SubTaskSpec]) -> str:
    """Preserve lookup handles when an admission/start response is ambiguous."""
    detail = f'{type(error).__name__}: {error}'
    return _swarm_tool_error('swarm_launch_unknown', retryable=False, message=detail,
        exception_type=type(error).__name__, submission_state='unknown', phase='dispatch',
        swarm_key=session.inbox_key, swarm_run_id=session.task_id,
        requested_agent_ids=[spec.id for spec in specs],
        next_action=(
            'Inspect get_agent_result using these original requested_agent_ids. '
            'The launch receipt is unconfirmed and children may already be running. '
            'Do not issue a replacement spawn or assume rollback.'))


# ═══════════════════════════════════════════════════════════
#  Aggregate child budgets
# ═══════════════════════════════════════════════════════════

def plan_child_execution_limits(parent_task: dict, wave_size: int):
    """Slice the spawning task's remaining execution budget across one wave (Rust-backed)."""
    limits = ((parent_task.get('config') or {}).get('executionLimits'))
    if limits is None or wave_size < 1:
        return None, None
    try:
        from lib.agent_core.execution_limits import validate_execution_limits
        validate_execution_limits(limits)
        max_tokens = limits['max_tokens']
        max_tool_calls = limits['max_tool_calls']
        deadline = limits['deadline']
    except (KeyError, TypeError, ValueError, OverflowError):
        return None, (0, 0)
    from lib.cost import normalize_usage
    used = normalize_usage(parent_task.get('usage'))
    child_used = normalize_usage(parent_task.get('_swarmChildUsage'))
    res = _exec_rust(
        "plan_child_execution_limits",
        max_tokens=max_tokens,
        max_tool_calls=max_tool_calls,
        deadline=deadline,
        used_input=int(used['input']),
        used_output=int(used['output']),
        child_input=int(child_used['input']),
        child_output=int(child_used['output']),
        admitted_tools=int(parent_task.get('_executionToolsAdmitted') or 0),
        wave_size=int(wave_size),
    )
    if res.get("exhausted") is not None:
        return None, tuple(res["exhausted"])
    return res.get("limits"), None


def _child_usage_rollup(task: dict):
    """Fold one completed child's bill into the spawning task's ledger."""
    if not isinstance((task.get('config') or {}).get('executionLimits'), dict):
        return None
    import threading

    def rollup(usage: dict, tool_calls: int) -> None:
        from lib.cost import merge_usage_totals
        lock = task.setdefault('_executionBudgetLock', threading.Lock())
        with lock:
            task['_swarmChildUsage'] = merge_usage_totals(
                task.get('_swarmChildUsage'), usage)
            task['_executionToolsAdmitted'] = int(task.get('_executionToolsAdmitted') or 0) + tool_calls

    return rollup


# ═══════════════════════════════════════════════════════════
#  Tool dispatch
# ═══════════════════════════════════════════════════════════

def execute_swarm_tool(fn_name: str, fn_args: dict, task: dict | None = None,
                       *,
                       cfg: dict | None = None,
                       all_tools: list | None = None,
                       project_path: str = '',
                       project_enabled: bool = False,
                       model: str = '',
                       thinking_enabled: bool | None = None,
                       search_mode: str = 'multi',
                       abort_check: Callable | None = None,
                       pending_input_check: Callable[[], bool] | None = None,
                       on_event: Callable | None = None,
                       retained_binding: dict | None = None,
                       ) -> str:
    """Dispatch one swarm tool call."""
    task = task or {}
    all_tools = all_tools or []
    task_id = task.get('id', 'unknown')
    phase = 'preparation'
    try:
        with _sessions_lock:
            _cleanup_stale_sessions()
        cfg = dict(cfg or {})
        if model:
            cfg['model'] = model
        from lib.tasks_pkg.child_invocation import inherit_child_config
        cfg.update(inherit_child_config(task.get('config') or {}, cfg))
        if thinking_enabled is not None:
            cfg['thinkingEnabled'] = thinking_enabled
        if search_mode:
            cfg['search_mode'] = search_mode
        model = cfg.get('model', '')
        thinking_enabled = cfg.get('thinkingEnabled')

        logger.info('[Swarm:%s] tool=%s args_keys=%s', task_id, fn_name, list(fn_args.keys()))

        phase = 'dispatch'
        if fn_name == 'spawn_agents':
            return _handle_spawn_agents(
                fn_args, task_id=task_id, task=task, cfg=cfg,
                all_tools=all_tools, model=model,
                thinking_enabled=thinking_enabled,
                project_path=project_path,
                abort_check=abort_check, on_event=on_event,
                retained_binding=retained_binding,
            )

        if fn_name in ('send_agent_message', 'get_agent_messages'):
            from lib.swarm import message_service
            from lib.swarm.run_messages import RunMessageError
            from lib.storage.errors import StorageError
            try:
                if 'retained_agent_id' in fn_args:
                    from lib.swarm import retained_messages
                    if fn_name == 'send_agent_message':
                        result = retained_messages.send(task, fn_args, cfg=cfg,
                            all_tools=all_tools, project_path=project_path,
                            on_event=on_event, abort_check=abort_check)
                    else:
                        result = retained_messages.read(task, fn_args, project_path=project_path)
                elif fn_name == 'send_agent_message':
                    from lib.swarm.team_messages import worker_binding
                    worker = worker_binding(task)
                    session = _get_session(worker['swarmKey'] if worker else swarm_key_for(task))
                    result = message_service.send(task, fn_args, session, abort_check=abort_check)
                else:
                    result = message_service.read(task, fn_args)
                if isinstance(result, dict) and result.get('status') == 'error':
                    # Stable reads can return an unresolved saved outcome instead
                    # of raising. Preserve its pinned assignment/authored evidence
                    # while projecting the same typed recovery as exception paths.
                    code = result.get('code') or 'message_submission_unknown'
                    state = result.get('submission_state') or 'unknown'
                    evidence = {key: value for key, value in result.items() if key not in {
                        'status', 'code', 'retryable', 'message', 'error',
                        'next_action', 'submission_state'}}
                    return _swarm_tool_error(code, retryable=False,
                        message=result.get('message') or '', submission_state=state,
                        next_action=_message_recovery_action(fn_name, fn_args, task,
                            code=code, submission_state=state), **evidence)
                return json.dumps(result, ensure_ascii=False)
            except RunMessageError as error:
                return _swarm_tool_error(error.code, retryable=False, message=str(error),
                    submission_state=error.submission_state,
                    next_action=_message_recovery_action(fn_name, fn_args, task,
                        code=error.code, submission_state=error.submission_state))
            except StorageError as error:
                # A retryable storage read/ACK is not permission to replay a write.
                return _swarm_tool_error(error.code,
                    retryable=error.retryable if fn_name == 'get_agent_messages' else False,
                    message=str(error), submission_state='unknown',
                    next_action=_message_recovery_action(fn_name, fn_args, task,
                        code=error.code, submission_state='unknown'))

        if fn_name == 'await_agents':
            return _handle_await_agents(
                fn_args, task_id=task_id, task=task, abort_check=abort_check,
                pending_input_check=pending_input_check)

        if fn_name == 'get_agent_result':
            return _handle_get_agent_result(fn_args, task_id=task_id, task=task)

        if fn_name in ('store_artifact', 'read_artifact', 'list_artifacts'):
            return _handle_artifact_tool(fn_name, fn_args, task_id)

        return f'Unknown swarm tool: {fn_name}'

    except Exception as e:
        logger.error('[Swarm:%s] Tool %s error: %s', task_id, fn_name, e, exc_info=True)
        from lib.swarm.team_messages import worker_binding
        controls = (
            _idle_coordinator_controls(task)
            if fn_name in {'send_agent_message', 'get_agent_messages'} and phase == 'dispatch'
            else []
        )
        return _exec_rust(
            "classify_tool_exception",
            fn_name=str(fn_name or ''),
            phase=phase,
            exc_type=type(e).__name__,
            exc_msg=str(e),
            fn_args=fn_args if isinstance(fn_args, dict) else {},
            is_worker=bool(worker_binding(task)),
            controls=controls,
        )


# ═══════════════════════════════════════════════════════════
#  spawn_agents — async; returns handle immediately
# ═══════════════════════════════════════════════════════════

def _reconcile_launch_interruption(task: dict) -> None:
    """Use local pre-enqueue evidence, not a missing resident handle."""
    identity = task.get('_swarmUnenqueuedRun')
    if identity is None:
        return
    if not reconcile_unenqueued_run(identity):
        from lib.storage.errors import StorageError
        raise StorageError('database_conflict', 'Prior unenqueued swarm retirement unconfirmed')
    if task.get('_swarmUnenqueuedRun') is identity:
        task.pop('_swarmUnenqueuedRun')


def _spawn_launch_handle(*, task_id: str, swarm_run_id: str, swarm_key: str,
                         is_followup: bool, orchestration: dict,
                         read_only_orchestration: bool,
                         specs: list[SubTaskSpec],
                         deduped_dropped: list[SubTaskSpec] = ()) -> dict:
    """Project an accepted wave without reading or changing execution state (Rust-backed)."""
    return _exec_rust(
        "spawn_launch_handle",
        task_id=task_id,
        swarm_run_id=swarm_run_id,
        swarm_key=swarm_key,
        is_followup=bool(is_followup),
        orchestration=orchestration,
        read_only_orchestration=bool(read_only_orchestration),
        specs=[
            {
                "id": s.id,
                "role": s.role,
                "objective": s.objective,
                "required_for_completion": s.required_for_completion,
            }
            for s in specs
        ],
        poll_wait_cap_s=int(POLL_WAIT_CAP_S),
        deduped_dropped=[
            {"id": s.id, "objective": s.objective}
            for s in deduped_dropped
        ],
    )


def _handle_spawn_agents(fn_args: dict, *,
                         task_id: str,
                         task: dict,
                         cfg: dict,
                         all_tools: list,
                         model: str,
                         thinking_enabled: bool | None,
                         project_path: str,
                         abort_check: Callable | None,
                         on_event: Callable | None,
                         retained_binding: dict | None = None) -> str:
    # Work on request-local copies: projecting read-only authority must not mutate
    # the parent task's sticky config or authority catalog for later rounds.
    cfg = dict(cfg or {})
    all_tools = list(all_tools or [])
    agents_data = fn_args.get('agents') or []
    if not agents_data:
        return _swarm_tool_error(
            'invalid_agents', retryable=True, message='no agents specified',
            next_action='Call spawn_agents with a non-empty agents array.')
    if not isinstance(agents_data, list):
        return _swarm_tool_error(
            'invalid_agents', retryable=True,
            message='agents must be an array.',
            next_action='Pass agents as an array of agent objects.')
    try:
        agents_data = expand_agent_templates(fn_args.get('templates'), agents_data)
        for agent_def in agents_data:
            if isinstance(agent_def, dict) and agent_def.get('output_schema') is not None:
                validate_output_schema(agent_def['output_schema'])
    except SpawnContractError as error:
        return _swarm_tool_error(error.code, retryable=True, message=error.message,
                                 next_action=error.next_action)
    parallel_ceiling = swarm_max_parallel()
    retry_ceiling = swarm_max_retries()
    orchestration = task.get('_toolOrchestration')
    orchestration = orchestration if isinstance(orchestration, dict) else {}
    limits = _exec_rust(
        "normalize_spawn_limits",
        cfg={"max_parallel": cfg.get("max_parallel"), "max_retries": cfg.get("max_retries")},
        parallel_ceiling=int(parallel_ceiling),
        retry_ceiling=int(retry_ceiling),
        orchestration=orchestration,
    )
    cfg['max_parallel'] = limits['max_parallel']
    cfg['max_retries'] = limits['max_retries']
    read_only_orchestration = bool(limits['read_only_orchestration'])
    if read_only_orchestration:
        from lib.swarm.routing import read_only_swarm_tools
        all_tools = read_only_swarm_tools(task, all_tools)

    norm = _exec_rust(
        "normalize_spawn_specs",
        agents_data=agents_data,
        legacy_retry_override=limits['legacy_retry_override'],
        retry_ceiling=int(retry_ceiling),
        retained_binding=retained_binding,
    )
    if not norm.get("ok"):
        err = norm["error"]
        return _swarm_tool_error(
            err["code"],
            retryable=bool(err.get("retryable", True)),
            message=err.get("message", ""),
            next_action=err.get("next_action", ""),
        )
    specs: list[SubTaskSpec] = [SubTaskSpec(**item) for item in norm["specs"]]

    # A bounded parent delegates only its remaining budget: every child runs
    # under its own slice, so one wave can never outspend the parent's envelope.
    per_child_limits, budget_exhausted = plan_child_execution_limits(task, len(specs))
    if budget_exhausted is not None:
        remaining_tokens, remaining_calls = budget_exhausted
        return _swarm_tool_error(
            'execution_budget_exhausted', retryable=False,
            message=(
                'The spawning task has exhausted its execution budget; no '
                'child agents can be admitted. Deliver with the evidence '
                'already gathered instead of delegating.'),
            next_action=(
                'Deliver with the evidence already gathered instead of '
                'delegating to child agents.'),
            remaining_tokens=remaining_tokens,
            remaining_tool_calls=remaining_calls)
    if per_child_limits:
        for spec in specs:
            spec.execution_limits = dict(per_child_limits)

    # Conversation-scoped session key (Option A): a swarm spawned on one
    # turn is reachable from later turns in the SAME conversation. Falls
    # back to task_id when there's no conv (tests, standalone).
    swarm_key = swarm_key_for(task)
    owner_id = task_user_id(task)
    from lib.swarm import persistence
    from lib.swarm.integration import _sql_lifecycle
    try:
        sql_lifecycle = not (task.get('_transientRuntime') or task.get('_invocationStorageFree')) and (
            persistence.uses_sql_lifecycle())
        if sql_lifecycle:
            _sql_lifecycle.require_current_attempt(task, owner=owner_id)
    except Exception as error:
        return _swarm_tool_error('swarm_persistence_unavailable', retryable=False,
                                 message=str(error), submission_state='rejected')

    # If a session already exists for this conversation, ADD to it instead
    session = _get_session(swarm_key)
    if session is not None and session.user_id != owner_id:
        logger.warning('[Swarm:%s] owner mismatch for existing session',
                       swarm_key)
        return _swarm_tool_error(
            'swarm_not_found', retryable=False,
            message='No swarm session exists for this conversation.',
            next_action='Call spawn_agents to start a new swarm session.')
    if (sql_lifecycle and session is not None and not _sql_lifecycle.matches_scope(
            getattr(session, '_sql_run_identity', None), task, project_path, owner=owner_id)):
        return _swarm_tool_error('swarm_scope_denied', retryable=False,
                                 message='No exact swarm in this task scope', submission_state='rejected')
    if session is not None and session.is_terminated:
        logger.info('[Swarm:%s] previous session terminated — recycling key', swarm_key)
        retired = _remove_session(swarm_key, expected=session, disposition='replacement')
        if sql_lifecycle and not retired:
            return _swarm_tool_error('swarm_retirement_unconfirmed', retryable=False,
                                     message='Prior swarm run was not retired', submission_state='rejected')
        session = None
    if session is not None:
        existing_contract = ((session._parent_task_proxy.get('config') or {})
                             .get('_toolOrchestration'))
        orch_check = _exec_rust(
            "check_existing_session_orchestration",
            read_only_orchestration=read_only_orchestration,
            existing_contract=existing_contract if isinstance(existing_contract, dict) else {},
        )
        if not orch_check.get("ok"):
            return orch_check["error_json"]
        read_only_orchestration = bool(orch_check["read_only_orchestration"])
        if orch_check.get("orchestration") is not None:
            orchestration = orch_check["orchestration"]
    # Prepare the complete wave before session registration or scheduling.
    # Initial, follow-up and retained launches use the same authority boundary.
    from lib.swarm.master import bind_assignment_contexts
    from lib.swarm.planner import resolve_execution_order
    try:
        resolve_execution_order(specs)
    except AgentDependencyCycleError as error:
        return _swarm_tool_error('agent_dependency_cycle', retryable=False,
            message=str(error), submission_state='rejected', phase='validation',
            next_action='Remove circular depends_on entries before submitting a new wave.')
    try:
        assignment_templates = bind_assignment_contexts(specs, parent_task=task,
                parent_config=cfg, all_tools=all_tools, model=model,
                project_path=project_path, thinking_enabled=thinking_enabled,
                abort_check=lambda: bool(task.get('aborted')) or (
                    task.get('status') not in ('done', 'completed', 'failed', 'error', 'cancelled')
                    and bool(abort_check and abort_check())),
                on_agent_usage=_child_usage_rollup(task),
                validate_only=retained_binding is None and session is None,
                wave_owner=session is not None)
    except Exception as error:
        logger.error('[Swarm:%s] assignment preparation failed', task_id, exc_info=True)
        detail = f'{type(error).__name__}: {error}'
        return _swarm_tool_error('swarm_context_preparation_failed', retryable=False,
            message=detail, summary=detail, exception_type=type(error).__name__,
            submission_state='rejected', phase='preparation',
            next_action=(
                'No child in this wave was submitted. Fix the reported execution '
                'configuration or authority problem before starting a new wave; '
                'existing swarm work is unchanged.'))
    # A fresh wave must be able to enqueue <swarm-update>s even if a prior
    # wave on this key was explicitly aborted (which tombstoned the inbox).
    agent_inbox.untombstone(swarm_key)

    swarm_id_existing = bool(session)
    # Per-agent logs stay task-scoped. Cross-turn reads require the durable
    # checkpoint's authorized spawning task, never a global log-name search.
    output_dir = _resolve_output_dir(task_id)

    # Conversation id for the durable push channel. Unlike ``on_event`` (the
    push_conv_id = (task.get('convId') or cfg.get('convId') or '')

    def _emit(ev: dict):
        # The SSE sink belongs to the SPAWNING turn and can raise once that
        if on_event:
            try:
                on_event(ev)
            except Exception as e:
                logger.debug('[Swarm:%s] SSE emit failed (turn likely detached): %s', task_id, e)
        if push_conv_id:
            try:
                from lib.agent_core.push import push_event
                push_event(
                    'swarm', push_conv_id,
                    {**ev, 'swarmId': session.task_id if session else task_id},
                    user_id=owner_id,
                )
            except Exception as e:
                # The push mirror is the ONLY channel that survives the
                logger.warning('[Swarm:%s] push mirror failed — detached panel '
                               'may miss event %s: %s',
                               task_id, ev.get('type'), e)

    # Resolve the settle hook through the facade package so a test that
    continuation_source = f'{task_id}:{uuid.uuid4().hex}'

    def _on_settled(k=swarm_key, owner=owner_id, source=continuation_source):
        import lib.swarm.integration as _pkg
        writer = {'expected_writer': (session.task_id, session._checkpoint_writer_epoch)} if sql_lifecycle else {}
        return _pkg._maybe_autocontinue(k, owner, source_id=source, **writer)

    deduped_dropped: list[SubTaskSpec] = []
    if session is None:
        run_id = f'swarm:{uuid.uuid4().hex}' if sql_lifecycle else task_id
        conv_id = task.get('convId', cfg.get('convId', '')) or ''
        # Consume the already validated session grant; do not compile/copy a
        # broader parent catalog again after preparation succeeded.
        template = assignment_templates.get(model)
        if template is None:
            # A retained initial run may override the root model. Its individual
            # grant remains authoritative; the session holds coordination only.
            template = assignment_templates[specs[0].model_override or model]
        from lib.tools.contracts import tool_schema_name
        task_cfg = task.get('config') or {}
        task_meta = {
            'config': {
                k: task_cfg[k]
                for k in ('_turnId', '_attemptId', 'browserClientId', 'model', 'routing', 'preferredProviderId')
                if k in task_cfg
            },
            'model': task.get('model'),
            '_transientRuntime': bool(task.get('_transientRuntime')),
            '_invocationStorageFree': bool(task.get('_invocationStorageFree')),
            '_requestedModelRef': task.get('_requestedModelRef'),
            '_pinned_provider_id': task.get('_pinned_provider_id'),
            '_tenant_id': task.get('_tenant_id'),
        }
        parent_cfg = _exec_rust(
            "build_spawn_parent_cfg",
            template_cfg=template['config'],
            template_tools=template['tools'],
            continuation_source=continuation_source,
            task_id=str(task_id),
            task_meta=task_meta,
            all_tool_names=[tool_schema_name(tool) for tool in all_tools],
            cfg_browser_client_id=cfg.get('browserClientId'),
            orchestration=orchestration,
            read_only_orchestration=bool(read_only_orchestration),
        )
        parent_cfg['_principalContext'] = task['_principalContext']

        session = MasterOrchestrator(
            task_id=run_id,
            conv_id=conv_id,
            user_id=owner_id,
            specs=specs,
            project_path=project_path,
            model=model,
            thinking_enabled=thinking_enabled,
            search_mode=cfg.get('search_mode', 'multi'),
            on_progress=_emit,
            # A session outlives its spawning turn. Never keep a generic
            # "parent no longer running" predicate armed after normal finish.
            abort_check=lambda: bool(task.get('aborted')) or (
                task.get('status') not in ('done', 'completed', 'failed', 'error', 'cancelled')
                and bool(abort_check and abort_check())),
            all_tools=all_tools,
            max_parallel=cfg['max_parallel'],
            max_retries=cfg['max_retries'],
            output_dir=output_dir,
            parent_config=parent_cfg,
            parent_task=task,
            inbox_key=swarm_key,
            on_settled=_on_settled,
            on_agent_usage=_child_usage_rollup(task),
        )
        session._transient_runtime = parent_cfg['_transientRuntime']
        session._spawning_task_id = task_id
        def durable_config():
            return _persist_config(cfg, model, thinking_enabled, project_path, parent_cfg,
                                   user_id=owner_id, parent_task=session._parent_task_proxy,
                                   tool_catalog=session.all_tools)

        if sql_lifecycle:
            try:
                saved_config = durable_config()
                session._sql_run_identity = persistence.run_identity(swarm_key, {
                    'config': saved_config, 'task_id': run_id, 'conv_id': conv_id})
            except Exception as error:
                session.abort()
                return _swarm_tool_error('swarm_context_preparation_failed', retryable=False,
                                         message=str(error), submission_state='rejected')
        try:
            if sql_lifecycle:
                _set_session(swarm_key, session, task_id=task_id, require_empty=True)
            else:
                _set_session(swarm_key, session, task_id=task_id)
        except SwarmSessionConflict as exc:
            session.abort()
            return _swarm_tool_error(
                'swarm_session_conflict', retryable=True, message=str(exc),
                next_action=(
                    'Retry this conversation after its ongoing recovery '
                    'activation finishes.'))

        # Registration excludes a concurrent recovery of this key, so rows an
        # earlier run left behind are recorded and reclaimed before this run's
        # session row replaces their header.
        admission_failure = None
        if sql_lifecycle:
            def before_initial_enqueue(accepted):
                nonlocal admission_failure
                try:
                    _reconcile_launch_interruption(task)
                    worker_start = _sql_lifecycle.persist_launch(session, task, saved_config, accepted)
                    from lib.swarm.master import release_assignment_owner
                    admitted_ids = {id(spec) for spec in accepted}
                    for spec in session.specs:
                        if id(spec) not in admitted_ids:
                            release_assignment_owner(spec)
                    session.specs = list(accepted)
                    return worker_start
                except BaseException as error:
                    admission_failure = error
                    raise
            session._before_initial_enqueue = before_initial_enqueue
        else:
            if not parent_cfg['_transientRuntime']:
                retire_previous_run_rows(swarm_key, task_id)
            # Preserve the native ordinary writer; it does not support exact shapes.
            try:
                persistence.save_session(swarm_key, conv_id=conv_id, task_id=task_id,
                    specs=[s.to_dict() for s in specs], config=durable_config(), status='running')
            except Exception as e:
                logger.debug('[Swarm:%s] session persist failed (non-fatal): %s', swarm_key, e)

        try:
            session.run_in_background()
        except AgentDependencyCycleError as e:
            # Cycle detection raised by add_specs
            logger.warning('[Swarm:%s] spawn_agents rejected: %s',
                           swarm_key, e)
            _remove_session(swarm_key, expected=session, preserve_durable=sql_lifecycle)
            return _swarm_tool_error(
                'agent_dependency_cycle', retryable=False,
                message=(
                    'Cycle detected in agent dependencies. Re-issue '
                    'spawn_agents without circular depends_on entries. '
                    f'Detail: {e}'),
                next_action=(
                    'Re-issue spawn_agents without circular depends_on '
                    'entries.'))
        except BaseException as error:
            if admission_failure is not None:
                stopped = session._aborted or task.get('aborted')
                session.abort()
                if stopped:
                    from ._state import _record_results_then_delete
                    _record_results_then_delete(swarm_key, session, disposition='stop')
                else:
                    task.setdefault('_swarmUnenqueuedRun', session._sql_run_identity)
                    try:
                        _reconcile_launch_interruption(task)
                    except Exception:
                        logger.warning('[Swarm:%s] exact launch retirement unconfirmed', run_id,
                                       exc_info=True)
                _remove_session(swarm_key, expected=session, preserve_durable=True)
                if not isinstance(error, Exception):
                    raise
                return _swarm_tool_error('swarm_durable_admission_failed', retryable=False,
                    message=str(error), submission_state='rejected',
                    next_action='No workers were enqueued. A fresh launch must pass admission.')
            if not isinstance(error, Exception):
                raise
            logger.error('[Swarm:%s] launch outcome unconfirmed', session.task_id, exc_info=True)
            return _uncertain_launch_error(error, session, specs)
        if sql_lifecycle:
            specs = session.specs
    else:
        # Existing live session — inject new specs into the running scheduler.
        # A live session reached from a later turn: alias this task_id so
        # await_agents / get_agent_result on THIS turn resolve to it.
        add_session_alias(task_id, swarm_key)
        roster_failure = None
        def before_followup_enqueue(accepted):
            nonlocal roster_failure
            try:
                worker_start = _sql_lifecycle.persist_roster(session, task, accepted)
                session.register_followup_specs(
                    accepted, parent_turn_id=str(task.get('_turnId') or ''))
                return worker_start
            except Exception as error:
                roster_failure = error
                raise

        try:
            if sql_lifecycle:
                accepted_specs = session._scheduler.add_specs(specs, before_enqueue=before_followup_enqueue)
            else:
                accepted_specs = session._scheduler.add_specs(specs)  # type: ignore[union-attr]
        except AgentDependencyCycleError as e:
            logger.warning('[Swarm:%s] follow-up spawn rejected: %s',
                           swarm_key, e)
            from lib.swarm.master import release_assignment_owner
            for spec in specs:
                release_assignment_owner(spec)
            return _swarm_tool_error(
                'agent_dependency_cycle', retryable=False,
                message=(
                    'Cycle detected when adding specs; existing swarm '
                    f'unchanged. Detail: {e}'),
                next_action=(
                    'Re-issue spawn_agents without circular depends_on '
                    'entries.'))
        except Exception as error:
            if roster_failure is not None:
                from lib.swarm.master import release_assignment_owner
                for spec in specs:
                    release_assignment_owner(spec)
                return _swarm_tool_error('swarm_durable_admission_failed', retryable=False,
                    message=str(error), submission_state='rejected',
                    next_action='No new workers were enqueued. Reconcile the exact durable roster before retrying.')
            logger.error('[Swarm:%s] launch outcome unconfirmed', session.task_id, exc_info=True)
            return _uncertain_launch_error(error, session, specs)
        from lib.swarm.master import release_assignment_owner
        accepted_ids = {id(spec) for spec in accepted_specs}
        for spec in specs:
            if id(spec) not in accepted_ids:
                release_assignment_owner(spec)
        if accepted_specs and not sql_lifecycle:
            # Track followup specs in MasterOrchestrator so ``get_status``
            # (and the /api/v1/swarm/status route) sees the full agent list.
            session.register_followup_specs(
                accepted_specs, parent_turn_id=str(task.get('_turnId') or ''))
            # Update the persisted spec set so a restart rehydrates the full
            # roster (first wave + this follow-up wave).
            try:
                if not sql_lifecycle:
                    persistence.save_session(
                        swarm_key,
                        conv_id=session.conv_id, task_id=session.task_id,
                        specs=[s.to_dict() for s in session.specs],
                        config=_persist_config(cfg, model, thinking_enabled,
                                               project_path,
                                               session._parent_task_proxy.get('config') or {},
                                               user_id=session.user_id),
                        status='running')
            except Exception as e:
                logger.debug('[Swarm:%s] followup session persist failed: %s',
                             swarm_key, e)
        if accepted_specs:
            _emit(_exec_rust(
                "build_spawn_more_event",
                swarm_key=swarm_key,
                accepted_specs=[
                    {
                        "id": s.id,
                        "role": s.role,
                        "objective": s.objective,
                        "required_for_completion": s.required_for_completion,
                        "depends_on": list(s.depends_on or []),
                    }
                    for s in accepted_specs
                ],
            ))
        accepted_ids = {s.id for s in accepted_specs}
        deduped_dropped = [s for s in specs if s.id not in accepted_ids]
        specs = accepted_specs

    handle = _spawn_launch_handle(
        task_id=task_id, swarm_run_id=session.task_id, swarm_key=swarm_key,
        is_followup=swarm_id_existing, orchestration=orchestration,
        read_only_orchestration=read_only_orchestration, specs=specs,
        deduped_dropped=deduped_dropped)
    _launched_lane = str(orchestration.get('multiAgent') or '').lower()
    if specs and _launched_lane in ('read_only', 'full'):
        # A successfully launched wave is actual adoption.  Merely exposing
        from lib.orchestration.adoption import record_orchestration_execution
        record_orchestration_execution(
            task, lane='multi_agent', kind='agent_wave',
            backend='local_swarm', status='launched',
            agent_count=len(specs))
    return json.dumps(handle, ensure_ascii=False)


def _session_matches_task(session: MasterOrchestrator, task: dict | None,
                          task_id: str) -> bool:
    """Result reads and waits cannot borrow another principal's live session."""
    try:
        if session.user_id != task_user_id(task):
            return False
    except ValueError:
        return False
    conv_id = task.get('convId') or ''
    if conv_id and session.conv_id != conv_id:
        return False
    if not conv_id and session.task_id != task_id:
        return False
    tenant_id = task.get('_tenant_id', (task.get('config') or {}).get('_tenant_id'))
    return tenant_scope(session._parent_task_proxy.get('_tenant_id')) == tenant_scope(tenant_id)


# ═══════════════════════════════════════════════════════════
#  await_agents
# ═══════════════════════════════════════════════════════════

def _handle_await_agents(fn_args: dict, *, task_id: str,
                         task: dict | None = None,
                         abort_check: Callable | None = None,
                         pending_input_check: Callable[[], bool] | None = None,
                         on_idle_timeout: Callable[[str], None] | None = None,
                         max_wait_s: float = AWAIT_AGENTS_HARD_CAP_SEC) -> str:
    # The retired await_agents tool keeps its 60-second cap; poll passes its own.
    # Resolve the conversation-scoped session (Option A): a "continue" turn
    # has a fresh task_id but the live swarm lives under the conv key.
    swarm_key = swarm_key_for(task) if task is not None else task_id
    session = _get_session(swarm_key) or _get_session(task_id)
    if session is not None and not _session_matches_task(session, task, task_id):
        return _swarm_tool_error(
            'swarm_scope_denied', retryable=False,
            message='No accessible swarm in this task scope.',
            next_action='Use a handle returned in the current conversation.')
    if session is not None:
        add_session_alias(task_id, swarm_key)
    if session is None:
        # Preserve authorized durable evidence without claiming a log is a
        # successful final result or a lost worker is still running.
        disk = _await_from_disk(task_id, fn_args, task=task)
        if disk is not None:
            return disk
        return _swarm_tool_error(
            'swarm_not_found', retryable=False,
            message=(
                'No accessible live swarm or recovered outcome in this scope.'),
            next_action=(
                'Check the returned agent handles and conversation before '
                'launching replacement work. For a background command, call poll with its '
                f'explicit id and wait_s between 0 and {POLL_WAIT_CAP_S}. No-ID poll() '
                'is only a snapshot.'))

    parsed = _exec_rust(
        "parse_await_tool_args",
        fn_args={k: fn_args.get(k) for k in ('ids', 'mode', 'timeout_seconds') if k in fn_args},
        max_wait_s=float(max_wait_s),
    )
    ids_in = parsed['ids']
    mode = parsed['mode']
    timeout = float(parsed['timeout'])
    if parsed['bad_timeout']:
        logger.debug('[Swarm] Bad await timeout %r, defaulting to 60s', fn_args.get('timeout_seconds'))
    if parsed['was_clamped']:
        logger.warning(
            '[Swarm:%s] await_agents requested timeout=%.0fs CLAMPED to hard '
            'cap %ss — a single await cannot block longer. If agents run '
            'longer than this, the call will time out (agents keep running); '
            'call poll with explicit agent ids and wait_s <= %s.',
            task_id, parsed['requested_timeout'], max_wait_s, POLL_WAIT_CAP_S)

    from lib.swarm.delivery import stage_tool_results
    result = session.await_agents(
        delivery_ack=lambda rows: stage_tool_results(task, session, rows),
        ids=[str(x) for x in ids_in] or None,
        mode=mode,
        timeout_seconds=timeout,

        **({'abort_check': abort_check} if abort_check is not None else {}),
        **({'pending_input_check': pending_input_check}
           if pending_input_check is not None else {}),
    )
    if (on_idle_timeout is not None and ids_in and result.get('timed_out') is True
            and not any(result.get(key) for key in ('completed', 'partial', 'unknown', 'cancelled', 'yield_reason'))
            and set(result.get('still_running', ())) == set(ids_in)):
        on_idle_timeout(session.continuation_source)
    result['status'] = 'ok'
    return json.dumps(result, ensure_ascii=False)


def _await_from_disk(task_id: str, fn_args: dict, *,
                     task: dict | None = None) -> str | None:
    """Recover explicit ids without promoting unknown evidence to completion (Rust-backed)."""
    ids_in = fn_args.get('ids') or []
    if not isinstance(ids_in, list) or not ids_in:
        return None
    str_ids = list(dict.fromkeys(str(raw_id) for raw_id in ids_in))
    recovered_by_id = {}
    for sid in str_ids:
        payload = recover_agent_result(sid, task_id=task_id, task=task)
        if payload is not None:
            recovered_by_id[sid] = payload
    res = _rust_op("snapshot")(
        "build_await_from_disk_response",
        ids_in=str_ids,
        recovered_by_id=recovered_by_id,
        mode=str(fn_args.get('mode', 'any')),
    )
    if res is None:
        return None
    return json.dumps(res, ensure_ascii=False)


# ═══════════════════════════════════════════════════════════
#  get_agent_result
# ═══════════════════════════════════════════════════════════

def _handle_get_agent_result(fn_args: dict, *, task_id: str,
                             task: dict | None = None) -> str:
    parsed = _exec_rust(
        "parse_get_agent_result_args",
        fn_args={k: fn_args.get(k) for k in ('swarm_run_id', 'agent_ids', 'agent_id') if k in fn_args},
    )
    if not parsed.get("ok"):
        return parsed["error_json"]
    swarm_run_id = parsed["swarm_run_id"]
    if parsed["batch"]:
        results = [
            _resolve_one_agent_result(sid, task_id=task_id, task=task, swarm_run_id=swarm_run_id)
            for sid in parsed["ids"]
        ]
        return json.dumps({'status': 'ok', 'results': results}, ensure_ascii=False)
    return json.dumps(
        _resolve_one_agent_result(parsed["agent_id"], task_id=task_id, task=task,
                                  swarm_run_id=swarm_run_id),
        ensure_ascii=False)


def _resolve_one_agent_result(agent_id: str, *, task_id: str,
                              task: dict | None = None,
                              swarm_run_id: str = '') -> dict:
    """Resolve one outcome (live session → scoped durable recovery evidence)."""
    swarm_key = swarm_key_for(task) if task is not None else task_id
    session = _get_session(swarm_key) or _get_session(task_id)
    if session is not None and not _session_matches_task(session, task, task_id):
        return json.loads(_swarm_tool_error(
            'swarm_scope_denied', retryable=False, found=False, agent_id=agent_id,
            message='No accessible agent in this task scope.',
            next_action='Use a handle returned in the current conversation.'))
    if session is not None:
        add_session_alias(task_id, swarm_key)
    if session is not None and swarm_run_id and session.task_id != swarm_run_id:
        session = None  # The live session is a later wave, not the named run.
    if session is not None:
        from lib.swarm.delivery import stage_tool_results
        payload = session.get_agent_result(agent_id,
            delivery_ack=lambda rows: stage_tool_results(task, session, rows))
        if payload.get('found'):
            payload['agent_status'] = payload.get('status', 'unknown')
            payload['status'] = 'ok'
            payload['swarm_run_id'] = session.task_id
            return payload
        # The live session does not know this id (e.g. recycled session).
        # Consult authorized durable evidence, never unrelated task logs.

    recovered = recover_agent_result(agent_id, task_id=task_id, task=task,
                                     swarm_run_id=swarm_run_id)
    if recovered is not None:
        return recovered
    if swarm_run_id:
        from lib.storage.errors import StorageError
        try:
            recorded = recover_run_result(agent_id, swarm_run_id=swarm_run_id,
                                          task_id=task_id, task=task)
        except StorageError as error:
            return json.loads(_swarm_tool_error(
                'swarm_result_unavailable', retryable=bool(error.retryable),
                found=False, agent_id=agent_id, swarm_run_id=swarm_run_id,
                message=f'The durable run result could not be read: {error.code}.',
                next_action=('Retry get_agent_result with the same swarm_run_id '
                             'and agent_id later. Do not infer the outcome or '
                             'relaunch the agent.')))
        if recorded is not None:
            return recorded

    if session is None:
        return json.loads(_swarm_tool_error(
            'swarm_not_found', retryable=False, found=False, agent_id=agent_id,
            **({'swarm_run_id': swarm_run_id} if swarm_run_id else {}),
            message=('No accessible live result or recovery evidence for '
                     f'agent {agent_id!r}. Its outcome is not verified.'),
            next_action=('Check the returned agent handle and conversation. A '
                         'result of an ended, evicted or earlier wave is read '
                         'with the swarm_run_id from its spawn_agents handle '
                         'or <swarm-update>. Do not infer success or duplicate '
                         'an unverified run.')))
    # Session live but agent genuinely unknown and no log on disk.
    payload = session.get_agent_result(agent_id)
    payload['status'] = 'ok' if payload.get('found') else 'error'
    return payload


# ═══════════════════════════════════════════════════════════
#  Artifact passthrough (master → live session's store)
# ═══════════════════════════════════════════════════════════

def _handle_artifact_tool(fn_name: str, fn_args: dict, task_id: str) -> str:
    session = _get_session(task_id)
    if not session:
        return ('No active swarm session — artifacts require an active '
                'spawn_agents call.')

    store = session.artifact_store

    if fn_name == 'store_artifact':
        key = fn_args.get('key', '')
        content = fn_args.get('content', '')
        if not key:
            return 'Error: key is required'
        store.put(key, content, writer_id='orchestrator',
                  tags=fn_args.get('tags', []))
        return f'Stored artifact "{key}" ({len(content):,} chars)'

    if fn_name == 'read_artifact':
        key = fn_args.get('key', '')
        if not key:
            return 'Error: key is required'
        content = store.get(key)
        if not content:
            available = store.list_keys()
            return (f'Artifact "{key}" not found. '
                    f'Available: {", ".join(available) or "(none)"}')
        return content

    if fn_name == 'list_artifacts':
        return store.summary()

    return f'Unknown artifact tool: {fn_name}'
