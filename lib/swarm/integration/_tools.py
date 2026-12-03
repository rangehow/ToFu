"""lib/swarm/integration/_tools.py — swarm tool dispatch + handlers (Rust-backed)."""

from __future__ import annotations

import json
import threading
import uuid
from collections.abc import Callable
from typing import Any

from lib import agent_inbox
from lib.identity import tenant_scope
from lib.log import get_logger
from lib.swarm._rust_bridge import op as _rust_op
from lib.swarm.integration._config import AWAIT_AGENTS_HARD_CAP_SEC, _persist_config, swarm_key_for
from lib.swarm.integration._logs import _resolve_output_dir
from lib.swarm.integration._recovery import recover_agent_result, recover_run_result
from lib.swarm.integration._state import (
    SwarmSessionConflict, _cleanup_stale_sessions, _get_session, _remove_session,
    _sessions_lock, _set_session, add_session_alias, reconcile_unenqueued_run,
    retire_previous_run_rows,
)
from lib.swarm.master import MasterOrchestrator, bind_assignment_contexts, release_assignment_owner
from lib.swarm.planner import AgentDependencyCycleError, resolve_execution_order
from lib.swarm.protocol import SubTaskSpec
from lib.swarm.resource_policy import swarm_max_parallel, swarm_max_retries
from lib.swarm.spawn_contracts import SpawnContractError, expand_agent_templates, validate_output_schema
from lib.tasks_pkg.manager import task_user_id
from lib.tools.poll import POLL_WAIT_CAP_S

logger = get_logger(__name__)
_exec_rust = _rust_op("execution")
_msgs_rust = _rust_op("messages")
_orch_rust = _rust_op("orchestrator")


def _swarm_tool_error(code: str, *, retryable: bool, message: str = '',
                      next_action: str = '', **context: Any) -> str:
    return _exec_rust(
        "swarm_tool_error", code=str(code or 'swarm_error'), retryable=bool(retryable),
        message=str(message or ''), next_action=str(next_action or ''), context=dict(context),
    )


def _named_error(kind: str, **params: Any) -> str:
    return _orch_rust("build_named_swarm_error", kind=kind, params=params)


def _idle_coordinator_controls(task: dict) -> list[str]:
    from lib.tools.contracts import tool_schema_name
    return sorted({tool_schema_name(t) for t in (task or {}).get('_executable_tool_catalog') or ()} & {'poll', 'kill'})


def _message_recovery_action(fn_name: str, fn_args: dict, task: dict, *,
                             code: str, submission_state: str) -> str:
    from lib.swarm.team_messages import is_team_worker
    return _msgs_rust(
        "message_recovery_action", fn_name=fn_name, fn_args=fn_args if isinstance(fn_args, dict) else {},
        is_worker=bool(is_team_worker(task)), code=str(code or ''),
        submission_state=str(submission_state or ''), controls=_idle_coordinator_controls(task),
    )


def _idle_coordinator_action(task: dict) -> str:
    return _msgs_rust("idle_coordinator_action", controls=_idle_coordinator_controls(task))


def _uncertain_launch_error(error: Exception, session: MasterOrchestrator, specs: list[SubTaskSpec]) -> str:
    return _named_error(
        "uncertain_launch", exception_type=type(error).__name__, message=str(error),
        swarm_key=session.inbox_key, swarm_run_id=session.task_id,
        requested_agent_ids=[s.id for s in specs],
    )


def plan_child_execution_limits(parent_task: dict, wave_size: int):
    limits = (parent_task.get('config') or {}).get('executionLimits')
    if limits is None or wave_size < 1:
        return None, None
    try:
        from lib.agent_core.execution_limits import validate_execution_limits
        validate_execution_limits(limits)
        max_tokens, max_tool_calls, deadline = limits['max_tokens'], limits['max_tool_calls'], limits['deadline']
    except (KeyError, TypeError, ValueError, OverflowError):
        return None, (0, 0)
    from lib.cost import normalize_usage
    used = normalize_usage(parent_task.get('usage'))
    child_used = normalize_usage(parent_task.get('_swarmChildUsage'))
    res = _exec_rust(
        "plan_child_execution_limits",
        max_tokens=max_tokens, max_tool_calls=max_tool_calls, deadline=deadline,
        used_input=int(used['input']), used_output=int(used['output']),
        child_input=int(child_used['input']), child_output=int(child_used['output']),
        admitted_tools=int(parent_task.get('_executionToolsAdmitted') or 0), wave_size=int(wave_size),
    )
    if res.get("exhausted") is not None:
        return None, tuple(res["exhausted"])
    return res.get("limits"), None


def _child_usage_rollup(task: dict):
    if not isinstance((task.get('config') or {}).get('executionLimits'), dict):
        return None

    def rollup(usage: dict, tool_calls: int) -> None:
        from lib.cost import merge_usage_totals
        lock = task.setdefault('_executionBudgetLock', threading.Lock())
        with lock:
            task['_swarmChildUsage'] = merge_usage_totals(task.get('_swarmChildUsage'), usage)
            task['_executionToolsAdmitted'] = int(task.get('_executionToolsAdmitted') or 0) + tool_calls

    return rollup


def execute_swarm_tool(
    fn_name: str, fn_args: dict, task: dict | None = None, *, cfg: dict | None = None,
    all_tools: list | None = None, project_path: str = '', project_enabled: bool = False,
    model: str = '', thinking_enabled: bool | None = None, search_mode: str = 'multi',
    abort_check: Callable | None = None, pending_input_check: Callable[[], bool] | None = None,
    on_event: Callable | None = None, retained_binding: dict | None = None,
) -> str:
    """Dispatch one swarm tool call."""
    task, all_tools = task or {}, all_tools or []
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
        model, thinking_enabled = cfg.get('model', ''), cfg.get('thinkingEnabled')
        logger.info('[Swarm:%s] tool=%s args_keys=%s', task_id, fn_name, list(fn_args.keys()))
        phase = 'dispatch'
        if fn_name == 'spawn_agents':
            return _handle_spawn_agents(
                fn_args, task_id=task_id, task=task, cfg=cfg, all_tools=all_tools, model=model,
                thinking_enabled=thinking_enabled, project_path=project_path,
                abort_check=abort_check, on_event=on_event, retained_binding=retained_binding,
            )
        if fn_name in ('send_agent_message', 'get_agent_messages'):
            return _handle_message_tool(fn_name, fn_args, task=task, cfg=cfg, all_tools=all_tools,
                                        project_path=project_path, on_event=on_event, abort_check=abort_check)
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
        controls = (_idle_coordinator_controls(task)
                    if fn_name in {'send_agent_message', 'get_agent_messages'} and phase == 'dispatch' else [])
        return _exec_rust(
            "classify_tool_exception", fn_name=str(fn_name or ''), phase=phase,
            exc_type=type(e).__name__, exc_msg=str(e),
            fn_args=fn_args if isinstance(fn_args, dict) else {},
            is_worker=bool(worker_binding(task)), controls=controls,
        )


def _handle_message_tool(fn_name: str, fn_args: dict, *, task: dict, cfg: dict, all_tools: list,
                         project_path: str, on_event, abort_check) -> str:
    from lib.storage.errors import StorageError
    from lib.swarm import message_service
    from lib.swarm.run_messages import RunMessageError
    try:
        if 'retained_agent_id' in fn_args:
            from lib.swarm import retained_messages
            result = (retained_messages.send(task, fn_args, cfg=cfg, all_tools=all_tools,
                                             project_path=project_path, on_event=on_event, abort_check=abort_check)
                      if fn_name == 'send_agent_message'
                      else retained_messages.read(task, fn_args, project_path=project_path))
        elif fn_name == 'send_agent_message':
            from lib.swarm.team_messages import worker_binding
            worker = worker_binding(task)
            session = _get_session(worker['swarmKey'] if worker else swarm_key_for(task))
            result = message_service.send(task, fn_args, session, abort_check=abort_check)
        else:
            result = message_service.read(task, fn_args)
        if isinstance(result, dict) and result.get('status') == 'error':
            code = result.get('code') or 'message_submission_unknown'
            state = result.get('submission_state') or 'unknown'
            return _orch_rust(
                "format_message_error_result", result=result,
                next_action=_message_recovery_action(fn_name, fn_args, task, code=code, submission_state=state),
            )
        return json.dumps(result, ensure_ascii=False)
    except RunMessageError as error:
        return _swarm_tool_error(
            error.code, retryable=False, message=str(error), submission_state=error.submission_state,
            next_action=_message_recovery_action(fn_name, fn_args, task, code=error.code,
                                                 submission_state=error.submission_state),
        )
    except StorageError as error:
        return _swarm_tool_error(
            error.code, retryable=error.retryable if fn_name == 'get_agent_messages' else False,
            message=str(error), submission_state='unknown',
            next_action=_message_recovery_action(fn_name, fn_args, task, code=error.code,
                                                 submission_state='unknown'),
        )


def _reconcile_launch_interruption(task: dict) -> None:
    identity = task.get('_swarmUnenqueuedRun')
    if identity is None:
        return
    if not reconcile_unenqueued_run(identity):
        from lib.storage.errors import StorageError
        raise StorageError('database_conflict', 'Prior unenqueued swarm retirement unconfirmed')
    if task.get('_swarmUnenqueuedRun') is identity:
        task.pop('_swarmUnenqueuedRun')


def _spawn_launch_handle(*, task_id: str, swarm_run_id: str, swarm_key: str,
                         is_followup: bool, orchestration: dict, read_only_orchestration: bool,
                         specs: list[SubTaskSpec], deduped_dropped: list[SubTaskSpec] = ()) -> dict:
    return _exec_rust(
        "spawn_launch_handle", task_id=task_id, swarm_run_id=swarm_run_id, swarm_key=swarm_key,
        is_followup=bool(is_followup), orchestration=orchestration,
        read_only_orchestration=bool(read_only_orchestration),
        specs=[{"id": s.id, "role": s.role, "objective": s.objective,
                "required_for_completion": s.required_for_completion} for s in specs],
        poll_wait_cap_s=int(POLL_WAIT_CAP_S),
        deduped_dropped=[{"id": s.id, "objective": s.objective} for s in deduped_dropped],
    )


def _handle_spawn_agents(
    fn_args: dict, *, task_id: str, task: dict, cfg: dict, all_tools: list, model: str,
    thinking_enabled: bool | None, project_path: str, abort_check: Callable | None,
    on_event: Callable | None, retained_binding: dict | None = None,
) -> str:
    cfg, all_tools = dict(cfg or {}), list(all_tools or [])
    agents_data = fn_args.get('agents') or []
    if not agents_data:
        return _named_error("invalid_agents_empty")
    if not isinstance(agents_data, list):
        return _named_error("invalid_agents_type")
    try:
        agents_data = expand_agent_templates(fn_args.get('templates'), agents_data)
        for ad in agents_data:
            if isinstance(ad, dict) and ad.get('output_schema') is not None:
                validate_output_schema(ad['output_schema'])
    except SpawnContractError as err:
        return _swarm_tool_error(err.code, retryable=True, message=err.message, next_action=err.next_action)

    retry_ceiling = swarm_max_retries()
    orchestration = task.get('_toolOrchestration')
    orchestration = orchestration if isinstance(orchestration, dict) else {}
    limits = _exec_rust(
        "normalize_spawn_limits",
        cfg={"max_parallel": cfg.get("max_parallel"), "max_retries": cfg.get("max_retries")},
        parallel_ceiling=int(swarm_max_parallel()), retry_ceiling=int(retry_ceiling),
        orchestration=orchestration,
    )
    cfg['max_parallel'], cfg['max_retries'] = limits['max_parallel'], limits['max_retries']
    read_only_orchestration = bool(limits['read_only_orchestration'])
    if read_only_orchestration:
        from lib.swarm.routing import read_only_swarm_tools
        all_tools = read_only_swarm_tools(task, all_tools)

    norm = _exec_rust(
        "normalize_spawn_specs", agents_data=agents_data,
        legacy_retry_override=limits['legacy_retry_override'],
        retry_ceiling=int(retry_ceiling), retained_binding=retained_binding,
    )
    if not norm.get("ok"):
        err = norm["error"]
        return _swarm_tool_error(err["code"], retryable=bool(err.get("retryable", True)),
                                 message=err.get("message", ""), next_action=err.get("next_action", ""))
    specs: list[SubTaskSpec] = [SubTaskSpec(**item) for item in norm["specs"]]

    per_child_limits, budget_exhausted = plan_child_execution_limits(task, len(specs))
    if budget_exhausted is not None:
        return _named_error("budget_exhausted", remaining_tokens=budget_exhausted[0],
                            remaining_tool_calls=budget_exhausted[1])
    if per_child_limits:
        for spec in specs:
            spec.execution_limits = dict(per_child_limits)

    swarm_key, owner_id = swarm_key_for(task), task_user_id(task)
    from lib.swarm import persistence
    from lib.swarm.integration import _sql_lifecycle
    try:
        sql_lifecycle = not (task.get('_transientRuntime') or task.get('_invocationStorageFree')) and (
            persistence.uses_sql_lifecycle())
        if sql_lifecycle:
            _sql_lifecycle.require_current_attempt(task, owner=owner_id)
    except Exception as error:
        return _named_error("persistence_unavailable", message=str(error))

    session = _get_session(swarm_key)
    if session is not None and session.user_id != owner_id:
        return _named_error("owner_mismatch")
    if (sql_lifecycle and session is not None and not _sql_lifecycle.matches_scope(
            getattr(session, '_sql_run_identity', None), task, project_path, owner=owner_id)):
        return _named_error("scope_denied_spawn")
    if session is not None and session.is_terminated:
        retired = _remove_session(swarm_key, expected=session, disposition='replacement')
        if sql_lifecycle and not retired:
            return _named_error("retirement_unconfirmed")
        session = None
    if session is not None:
        existing_contract = (session._parent_task_proxy.get('config') or {}).get('_toolOrchestration')
        orch_check = _exec_rust(
            "check_existing_session_orchestration", read_only_orchestration=read_only_orchestration,
            existing_contract=existing_contract if isinstance(existing_contract, dict) else {},
        )
        if not orch_check.get("ok"):
            return orch_check["error_json"]
        read_only_orchestration = bool(orch_check["read_only_orchestration"])
        if orch_check.get("orchestration") is not None:
            orchestration = orch_check["orchestration"]

    try:
        resolve_execution_order(specs)
    except AgentDependencyCycleError as error:
        return _named_error("cycle_validation", message=str(error))

    caller_abort = lambda: bool(task.get('aborted')) or (
        task.get('status') not in ('done', 'completed', 'failed', 'error', 'cancelled')
        and bool(abort_check and abort_check()))
    try:
        assignment_templates = bind_assignment_contexts(
            specs, parent_task=task, parent_config=cfg, all_tools=all_tools, model=model,
            project_path=project_path, thinking_enabled=thinking_enabled,
            abort_check=caller_abort, on_agent_usage=_child_usage_rollup(task),
            validate_only=retained_binding is None and session is None, wave_owner=session is not None,
        )
    except Exception as error:
        logger.error('[Swarm:%s] assignment preparation failed', task_id, exc_info=True)
        return _named_error("context_prep_failed", exception_type=type(error).__name__, message=str(error))

    agent_inbox.untombstone(swarm_key)
    swarm_id_existing = bool(session)
    output_dir = _resolve_output_dir(task_id)
    push_conv_id = task.get('convId') or cfg.get('convId') or ''

    def _emit(ev: dict):
        if on_event:
            try:
                on_event(ev)
            except Exception as e:
                logger.debug('[Swarm:%s] SSE emit failed: %s', task_id, e)
        if push_conv_id:
            try:
                from lib.agent_core.push import push_event
                push_event('swarm', push_conv_id,
                           {**ev, 'swarmId': session.task_id if session else task_id}, user_id=owner_id)
            except Exception as e:
                logger.warning('[Swarm:%s] push mirror failed (%s): %s', task_id, ev.get('type'), e)

    continuation_source = f'{task_id}:{uuid.uuid4().hex}'

    def _on_settled(k=swarm_key, owner=owner_id, source=continuation_source):
        import lib.swarm.integration as _pkg
        writer = {'expected_writer': (session.task_id, session._checkpoint_writer_epoch)} if sql_lifecycle else {}
        return _pkg._maybe_autocontinue(k, owner, source_id=source, **writer)

    deduped_dropped: list[SubTaskSpec] = []
    if session is None:
        run_id = f'swarm:{uuid.uuid4().hex}' if sql_lifecycle else task_id
        conv_id = task.get('convId', cfg.get('convId', '')) or ''
        template = assignment_templates.get(model) or assignment_templates[specs[0].model_override or model]
        from lib.tools.contracts import tool_schema_name
        task_cfg = task.get('config') or {}
        task_meta = {
            'config': {k: task_cfg[k] for k in (
                '_turnId', '_attemptId', 'browserClientId', 'model', 'routing', 'preferredProviderId')
                if k in task_cfg},
            'model': task.get('model'), '_transientRuntime': bool(task.get('_transientRuntime')),
            '_invocationStorageFree': bool(task.get('_invocationStorageFree')),
            '_requestedModelRef': task.get('_requestedModelRef'),
            '_pinned_provider_id': task.get('_pinned_provider_id'), '_tenant_id': task.get('_tenant_id'),
        }
        parent_cfg = _exec_rust(
            "build_spawn_parent_cfg", template_cfg=template['config'], template_tools=template['tools'],
            continuation_source=continuation_source, task_id=str(task_id), task_meta=task_meta,
            all_tool_names=[tool_schema_name(t) for t in all_tools],
            cfg_browser_client_id=cfg.get('browserClientId'),
            orchestration=orchestration, read_only_orchestration=bool(read_only_orchestration),
        )
        parent_cfg['_principalContext'] = task['_principalContext']
        session = MasterOrchestrator(
            task_id=run_id, conv_id=conv_id, user_id=owner_id, specs=specs,
            project_path=project_path, model=model, thinking_enabled=thinking_enabled,
            search_mode=cfg.get('search_mode', 'multi'), on_progress=_emit, abort_check=caller_abort,
            all_tools=all_tools, max_parallel=cfg['max_parallel'], max_retries=cfg['max_retries'],
            output_dir=output_dir, parent_config=parent_cfg, parent_task=task,
            inbox_key=swarm_key, on_settled=_on_settled, on_agent_usage=_child_usage_rollup(task),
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
                session._sql_run_identity = persistence.run_identity(
                    swarm_key, {'config': saved_config, 'task_id': run_id, 'conv_id': conv_id})
            except Exception as error:
                session.abort()
                return _named_error("sql_config_failed", message=str(error))
        try:
            _set_session(swarm_key, session, task_id=task_id,
                         **({'require_empty': True} if sql_lifecycle else {}))
        except SwarmSessionConflict as exc:
            session.abort()
            return _named_error("session_conflict", message=str(exc))

        admission_failure = None
        if sql_lifecycle:
            def before_initial_enqueue(accepted):
                nonlocal admission_failure
                try:
                    _reconcile_launch_interruption(task)
                    worker_start = _sql_lifecycle.persist_launch(session, task, saved_config, accepted)
                    admitted_ids = {id(s) for s in accepted}
                    for s in session.specs:
                        if id(s) not in admitted_ids:
                            release_assignment_owner(s)
                    session.specs = list(accepted)
                    return worker_start
                except BaseException as error:
                    admission_failure = error
                    raise
            session._before_initial_enqueue = before_initial_enqueue
        else:
            if not parent_cfg['_transientRuntime']:
                retire_previous_run_rows(swarm_key, task_id)
            try:
                persistence.save_session(swarm_key, conv_id=conv_id, task_id=task_id,
                                         specs=[s.to_dict() for s in specs], config=durable_config(), status='running')
            except Exception as e:
                logger.debug('[Swarm:%s] session persist failed (non-fatal): %s', swarm_key, e)

        try:
            session.run_in_background()
        except AgentDependencyCycleError as e:
            _remove_session(swarm_key, expected=session, preserve_durable=sql_lifecycle)
            return _named_error("cycle_spawn", message=str(e))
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
                        logger.warning('[Swarm:%s] exact launch retirement unconfirmed', run_id, exc_info=True)
                _remove_session(swarm_key, expected=session, preserve_durable=True)
                if not isinstance(error, Exception):
                    raise
                return _named_error("durable_admission_initial", message=str(error))
            if not isinstance(error, Exception):
                raise
            logger.error('[Swarm:%s] launch outcome unconfirmed', session.task_id, exc_info=True)
            return _uncertain_launch_error(error, session, specs)
        if sql_lifecycle:
            specs = session.specs
    else:
        add_session_alias(task_id, swarm_key)
        roster_failure = None

        def before_followup_enqueue(accepted):
            nonlocal roster_failure
            try:
                worker_start = _sql_lifecycle.persist_roster(session, task, accepted)
                session.register_followup_specs(accepted, parent_turn_id=str(task.get('_turnId') or ''))
                return worker_start
            except Exception as error:
                roster_failure = error
                raise

        try:
            accepted_specs = (session._scheduler.add_specs(specs, before_enqueue=before_followup_enqueue)
                              if sql_lifecycle else session._scheduler.add_specs(specs))
        except AgentDependencyCycleError as e:
            for s in specs:
                release_assignment_owner(s)
            return _named_error("cycle_followup", message=str(e))
        except Exception as error:
            if roster_failure is not None:
                for s in specs:
                    release_assignment_owner(s)
                return _named_error("durable_admission_followup", message=str(error))
            logger.error('[Swarm:%s] launch outcome unconfirmed', session.task_id, exc_info=True)
            return _uncertain_launch_error(error, session, specs)
        accepted_obj_ids = {id(s) for s in accepted_specs}
        for s in specs:
            if id(s) not in accepted_obj_ids:
                release_assignment_owner(s)
        if accepted_specs and not sql_lifecycle:
            session.register_followup_specs(accepted_specs, parent_turn_id=str(task.get('_turnId') or ''))
            try:
                persistence.save_session(
                    swarm_key, conv_id=session.conv_id, task_id=session.task_id,
                    specs=[s.to_dict() for s in session.specs],
                    config=_persist_config(cfg, model, thinking_enabled, project_path,
                                           session._parent_task_proxy.get('config') or {}, user_id=session.user_id),
                    status='running')
            except Exception as e:
                logger.debug('[Swarm:%s] followup session persist failed: %s', swarm_key, e)
        if accepted_specs:
            _emit(_exec_rust(
                "build_spawn_more_event", swarm_key=swarm_key,
                accepted_specs=[
                    {"id": s.id, "role": s.role, "objective": s.objective,
                     "required_for_completion": s.required_for_completion,
                     "depends_on": list(s.depends_on or [])}
                    for s in accepted_specs
                ],
            ))
        accepted_ids = {s.id for s in accepted_specs}
        deduped_dropped = [s for s in specs if s.id not in accepted_ids]
        specs = accepted_specs

    handle = _spawn_launch_handle(
        task_id=task_id, swarm_run_id=session.task_id, swarm_key=swarm_key,
        is_followup=swarm_id_existing, orchestration=orchestration,
        read_only_orchestration=read_only_orchestration, specs=specs, deduped_dropped=deduped_dropped)
    if specs and str(orchestration.get('multiAgent') or '').lower() in ('read_only', 'full'):
        from lib.orchestration.adoption import record_orchestration_execution
        record_orchestration_execution(
            task, lane='multi_agent', kind='agent_wave', backend='local_swarm',
            status='launched', agent_count=len(specs))
    return json.dumps(handle, ensure_ascii=False)


def _session_matches_task(session: MasterOrchestrator, task: dict | None, task_id: str) -> bool:
    try:
        uid = int(task_user_id(task))
    except ValueError:
        return False
    tenant_id = task.get('_tenant_id', (task.get('config') or {}).get('_tenant_id'))
    return bool(_orch_rust(
        "check_session_matches_task",
        session_user_id=int(session.user_id), task_user_id=uid,
        session_conv_id=str(session.conv_id or ''), task_conv_id=str(task.get('convId') or ''),
        session_task_id=str(session.task_id or ''), task_id=str(task_id or ''),
        session_tenant_scope=str(tenant_scope(session._parent_task_proxy.get('_tenant_id')) or ''),
        task_tenant_scope=str(tenant_scope(tenant_id) or ''),
    ))


def _handle_await_agents(
    fn_args: dict, *, task_id: str, task: dict | None = None,
    abort_check: Callable | None = None, pending_input_check: Callable[[], bool] | None = None,
    on_idle_timeout: Callable[[str], None] | None = None,
    max_wait_s: float = AWAIT_AGENTS_HARD_CAP_SEC,
) -> str:
    swarm_key = swarm_key_for(task) if task is not None else task_id
    session = _get_session(swarm_key) or _get_session(task_id)
    if session is not None and not _session_matches_task(session, task, task_id):
        return _named_error("await_scope_denied")
    if session is not None:
        add_session_alias(task_id, swarm_key)
    else:
        disk = _await_from_disk(task_id, fn_args, task=task)
        return disk if disk is not None else _named_error("await_not_found", poll_wait_cap_s=int(POLL_WAIT_CAP_S))

    parsed = _exec_rust(
        "parse_await_tool_args",
        fn_args={k: fn_args.get(k) for k in ('ids', 'mode', 'timeout_seconds') if k in fn_args},
        max_wait_s=float(max_wait_s),
    )
    ids_in = parsed['ids']
    from lib.swarm.delivery import stage_tool_results
    result = session.await_agents(
        delivery_ack=lambda rows: stage_tool_results(task, session, rows),
        ids=[str(x) for x in ids_in] or None, mode=parsed['mode'], timeout_seconds=float(parsed['timeout']),
        **({'abort_check': abort_check} if abort_check is not None else {}),
        **({'pending_input_check': pending_input_check} if pending_input_check is not None else {}),
    )
    if on_idle_timeout is not None and _orch_rust(
        "check_idle_timeout_trigger", ids_in=[str(x) for x in (ids_in or [])], result=result,
    ):
        on_idle_timeout(session.continuation_source)
    result['status'] = 'ok'
    return json.dumps(result, ensure_ascii=False)


def _await_from_disk(task_id: str, fn_args: dict, *, task: dict | None = None) -> str | None:
    ids_in = fn_args.get('ids') or []
    if not isinstance(ids_in, list) or not ids_in:
        return None
    str_ids = list(dict.fromkeys(str(raw_id) for raw_id in ids_in))
    recovered_by_id = {
        sid: payload for sid in str_ids
        if (payload := recover_agent_result(sid, task_id=task_id, task=task)) is not None
    }
    res = _rust_op("snapshot")(
        "build_await_from_disk_response",
        ids_in=str_ids, recovered_by_id=recovered_by_id, mode=str(fn_args.get('mode', 'any')),
    )
    return json.dumps(res, ensure_ascii=False) if res is not None else None


def _handle_get_agent_result(fn_args: dict, *, task_id: str, task: dict | None = None) -> str:
    parsed = _exec_rust(
        "parse_get_agent_result_args",
        fn_args={k: fn_args.get(k) for k in ('swarm_run_id', 'agent_ids', 'agent_id') if k in fn_args},
    )
    if not parsed.get("ok"):
        return parsed["error_json"]
    swarm_run_id = parsed["swarm_run_id"]
    if parsed["batch"]:
        results = [_resolve_one_agent_result(sid, task_id=task_id, task=task, swarm_run_id=swarm_run_id)
                   for sid in parsed["ids"]]
        return json.dumps({'status': 'ok', 'results': results}, ensure_ascii=False)
    return json.dumps(
        _resolve_one_agent_result(parsed["agent_id"], task_id=task_id, task=task, swarm_run_id=swarm_run_id),
        ensure_ascii=False)


def _resolve_one_agent_result(agent_id: str, *, task_id: str, task: dict | None = None,
                              swarm_run_id: str = '') -> dict:
    swarm_key = swarm_key_for(task) if task is not None else task_id
    session = _get_session(swarm_key) or _get_session(task_id)
    if session is not None and not _session_matches_task(session, task, task_id):
        return json.loads(_named_error("result_scope_denied", agent_id=agent_id))
    if session is not None:
        add_session_alias(task_id, swarm_key)
    if session is not None and swarm_run_id and session.task_id != swarm_run_id:
        session = None
    if session is not None:
        from lib.swarm.delivery import stage_tool_results
        payload = session.get_agent_result(
            agent_id, delivery_ack=lambda rows: stage_tool_results(task, session, rows))
        if payload.get('found'):
            payload.update(agent_status=payload.get('status', 'unknown'), status='ok', swarm_run_id=session.task_id)
            return payload

    recovered = recover_agent_result(agent_id, task_id=task_id, task=task, swarm_run_id=swarm_run_id)
    if recovered is not None:
        return recovered
    if swarm_run_id:
        from lib.storage.errors import StorageError
        try:
            recorded = recover_run_result(agent_id, swarm_run_id=swarm_run_id, task_id=task_id, task=task)
        except StorageError as error:
            return json.loads(_named_error("result_unavailable", agent_id=agent_id,
                                           swarm_run_id=swarm_run_id, retryable=bool(error.retryable),
                                           error_code=str(error.code)))
        if recorded is not None:
            return recorded
    if session is None:
        return json.loads(_named_error("result_not_found", agent_id=agent_id, swarm_run_id=swarm_run_id))
    payload = session.get_agent_result(agent_id)
    payload['status'] = 'ok' if payload.get('found') else 'error'
    return payload


def _handle_artifact_tool(fn_name: str, fn_args: dict, task_id: str) -> str:
    session = _get_session(task_id)
    if not session:
        return 'No active swarm session — artifacts require an active spawn_agents call.'
    store = session.artifact_store
    if fn_name == 'store_artifact':
        key, content = fn_args.get('key', ''), fn_args.get('content', '')
        if not key:
            return _orch_rust("format_artifact_tool_reply", kind="missing_key", quote_key_in_err=False)
        store.put(key, content, writer_id='orchestrator', tags=fn_args.get('tags', []))
        return _orch_rust("format_artifact_tool_reply", kind="stored", key=key, content_len=len(content))
    if fn_name == 'read_artifact':
        key = fn_args.get('key', '')
        if not key:
            return _orch_rust("format_artifact_tool_reply", kind="missing_key", quote_key_in_err=False)
        content = store.get(key)
        return content if content else _orch_rust(
            "format_artifact_tool_reply", kind="not_found", key=key, available=store.list_keys())
    if fn_name == 'list_artifacts':
        return store.summary()
    return _orch_rust("format_artifact_tool_reply", kind=fn_name)
