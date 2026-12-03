"""lib/swarm/integration/_rehydrate.py — resume swarms after a server restart (Rust-backed)."""

from __future__ import annotations

from copy import deepcopy
import os
from pathlib import Path
import time

from lib import agent_inbox
from lib.identity import PrincipalContext, require_user_id
from lib.log import get_logger
from lib.swarm._rust_bridge import op as _rust_op
from lib.swarm.integration._logs import _resolve_output_dir
from lib.swarm.integration._state import _get_session, _remove_session, _set_session
from lib.swarm.master import MasterOrchestrator
from lib.swarm.protocol import SubTaskSpec

logger = get_logger(__name__)
_exec_rust = _rust_op("execution")
_rec_rust = _rust_op("recovery")
_life_rust = _rust_op("lifecycle")

_DURABLE_ROOT_PREFIX = 'conversation-attempt:'


def _rebuild_tool_list(config: dict) -> list:
    """Rebuild the sub-agent tool schema list from a persisted session config."""
    try:
        if 'tool_catalog' in config:
            catalog = config['tool_catalog']
            if not isinstance(catalog, list):
                raise ValueError('Invalid durable swarm tool catalog')
            return deepcopy(catalog)
        from lib.tasks_pkg.model_config import _assemble_tool_list
        p = _life_rust("build_rebuild_tool_cfg", config=config)
        tool_list, _has = _assemble_tool_list(
            p["cfg"], p["project_path"], bool(p["project_path"]), 'swarm-rehydrate',
            p["search_mode"], p["search_enabled"], p["fetch_enabled"], p["code_exec_enabled"],
            p["browser_enabled"], p["desktop_enabled"],
            image_gen_enabled=p["image_gen_enabled"], scheduler_enabled=p["scheduler_enabled"],
        )
        return tool_list or []
    except Exception as e:
        logger.warning('[Swarm] tool-list rebuild on rehydrate failed: %s', e, exc_info=True)
        raise RuntimeError('Swarm recovery tool authority could not be rebuilt') from e


def _recovery_allowed(sess: dict, *, user_id: int) -> bool:
    if not _life_rust("check_terminated_recovery_allowed", sess=sess):
        return False
    conv_id = sess.get('conv_id') or ''
    if not conv_id:
        return True
    parent = (sess.get('config') or {}).get('parent_cfg') or {}
    if sess.get('status') == 'running' and parent.get('_swarmParentTurnId') and parent.get('_swarmParentAttemptId'):
        try:
            from lib.swarm.restart_recovery import detached_recovery_allowed
            return detached_recovery_allowed(sess, user_id=user_id)
        except Exception:
            logger.warning('[Swarm:%s] detached recovery authority unavailable', conv_id, exc_info=True)
            return False
    try:
        from lib.swarm.restart_recovery import read_recovery_turns
        turns = read_recovery_turns(conv_id, user_id=user_id, lane_id='main', limit=1).get('turns') or []
        return bool(turns) and turns[-1].get('status') not in ('cancelled', 'aborted', 'interrupted')
    except Exception:
        logger.warning('[Swarm:%s] restart authority unavailable', conv_id, exc_info=True)
        return False


def _restore_execution_context(config: dict) -> dict:
    checkout_mismatch = False
    if isinstance(config, dict) and config.get('workspace_execution_context') is None:
        from lib.tasks_pkg.workspace_delivery import WorkspaceBindingError, _checkout
        try:
            checkout = _checkout(config.get('project_path') or '')
        except WorkspaceBindingError as error:
            raise ValueError('Legacy swarm workspace identity is unavailable') from error
        checkout_mismatch = bool(checkout and checkout[0] != checkout[1])
    res = _rec_rust("validate_workspace_execution_context", config=config, checkout_mismatch=checkout_mismatch)
    if not res.get("ok"):
        raise ValueError(res.get("message") or 'Invalid durable workspace execution snapshot')
    return res["context"]


def _continue_execution_parent(config: dict, task: dict) -> dict:
    context = _restore_execution_context(config)
    if not context:
        return task
    from lib.agent_core.execution_budget import share_execution_budget
    from lib.project_dispatch.admission import share_dispatch_root
    from lib.project_mod.config import build_root_policy
    from lib.tasks_pkg.native_parent import share_native_parent
    from lib.tasks_pkg.workspace_delivery import (
        _checkout, ensure_execution_roots, execution_repositories, route_project_tool_args,
    )
    rows = context['_workspaceExecution']['repositories']
    for row in rows:
        if _checkout(row['workspacePath']) != (os.path.realpath(row['workspacePath']), os.path.realpath(row['canonicalRoot'])):
            raise ValueError('Original swarm workspace is unavailable or mismatched')
    current_cfg = task.get('config') or {}
    current_policy = ensure_execution_roots(task)
    if current_policy is None:
        path = task.get('projectPath') or current_cfg.get('projectPath')
        if not path:
            raise ValueError('Continue has no current workspace authority')
        current_policy = build_root_policy(path, current_cfg.get('projectPaths'), current_cfg.get('readOnlyPaths'))

    def remap(path, repositories, source, target):
        path = os.path.realpath(path)
        for row in sorted(repositories, key=lambda r: -len(r[source])):
            try:
                return str(Path(row[target]) / Path(path).relative_to(os.path.realpath(row[source])))
            except ValueError:
                continue
        return path

    restored_roots, current_roots = context['_workspaceRootPolicy']['roots'], current_policy['roots']
    cur_repos = execution_repositories(task)
    inter = _exec_rust(
        "intersect_continue_roots",
        restored_roots=restored_roots,
        restored_real_paths={k: os.path.realpath(v['path']) for k, v in restored_roots.items()},
        routed_currents={
            k: os.path.realpath(route_project_tool_args(
                task, 'read_files', {'path': remap(v['path'], rows, 'workspacePath', 'canonicalRoot')})['path'])
            for k, v in restored_roots.items()
        },
        current_roots=current_roots,
        current_real_paths={k: os.path.realpath(v['path']) for k, v in current_roots.items()},
        mapped_originals={
            k: remap(remap(v['path'], cur_repos, 'workspacePath', 'canonicalRoot'),
                     rows, 'canonicalRoot', 'workspacePath')
            for k, v in current_roots.items()
        },
    )
    if not inter.get("ok"):
        raise ValueError(inter.get("message") or 'Original swarm root is no longer declared by Continue')
    context['_workspaceRootPolicy']['roots'] = inter['roots']
    parent = {k: v for k, v in task.items() if not k.startswith('_workspaceDelivery') and k != '_workspaceRegistration'}
    parent.update(context)
    share_execution_budget(task, parent)
    share_native_parent(task, parent)
    share_dispatch_root(task, parent)
    return parent


def _rehydrate_one(sess: dict, *, resume_task: dict | None = None, tool_list: list | None = None) -> bool:
    from lib.swarm.restart_recovery import recovery_lock
    with recovery_lock(str(sess.get('swarm_key') or '')):
        try:
            return _rehydrate_one_locked(sess, resume_task=resume_task, tool_list=tool_list)
        except Exception as error:
            if resume_task is not None:
                _record_sql_activation_failure(sess, resume_task, error)
            raise


def _record_sql_activation_failure(sess, task, error):
    from lib.storage.errors import StorageError
    from lib.swarm import persistence
    if not isinstance(sess, persistence.SqlSessionSnapshot) or task.get('aborted'):
        return
    try:
        identity = persistence.run_identity(sess['swarm_key'], sess)
        ambiguous = any(isinstance(exc, (StorageError, TimeoutError)) for exc in (error, error.__cause__))
        persistence.rebind_continue(identity, sess, sess['config'], task,
                                    activation_failed=True, unbound_only=ambiguous)
    except Exception:
        logger.debug('[Swarm:%s] failed activation marker not admitted', sess['swarm_key'], exc_info=True)


def _session_owner_task(sess: dict) -> str:
    return _life_rust("extract_session_owner_task", sess=sess)


def _claim_swarm_key(context) -> str:
    from lib.swarm.integration._config import swarm_key_for
    return swarm_key_for({'convId': str(context.claim.payload.get('conversationId') or '')})


def _owning_job_unfinished(task_id: str, *, user_id: int) -> bool:
    from lib.storage import get_storage_client
    from lib.storage.generated_worker_job_contract import WORKER_TERMINAL_STATES
    job = get_storage_client().query('worker_job.get', {'task_id': task_id, 'user_id': user_id})
    return job is not None and job.get('status') not in WORKER_TERMINAL_STATES


def detached_swarm_unfinished(context) -> bool:
    from lib.swarm import persistence
    sess = persistence.load_session(_claim_swarm_key(context), required=True)
    return (sess is not None and sess.get('status') == 'running'
            and _session_owner_task(sess) == context.claim.task_id)


def resume_detached_swarm_for_claim(context) -> bool:
    from lib.swarm import persistence
    from lib.swarm.restart_recovery import recovery_lock
    key = _claim_swarm_key(context)
    with recovery_lock(key):
        if _get_session(key) is not None:
            return False
        sess = persistence.load_session(key, required=True)
        return _rehydrate_one_locked(sess, worker_context=context) if sess is not None else False


def _rehydrate_one_locked(sess: dict, *, resume_task: dict | None = None,
                          tool_list: list | None = None, worker_context=None) -> bool:
    swarm_key = sess.get('swarm_key', '')
    if not swarm_key or _get_session(swarm_key) is not None:
        return False
    specs = [SubTaskSpec.from_dict(d) for d in (sess.get('specs') or [])]
    if not specs:
        return False
    config = sess.get('config') or {}
    try:
        owner_user_id = require_user_id(
            config.get('user_id') if isinstance(config, dict) else None, context='durable swarm owner')
    except ValueError:
        from lib.swarm import persistence
        persistence.quarantine_ownerless_session(swarm_key)
        return False

    conv_id, task_id = sess.get('conv_id', '') or '', sess.get('task_id', '') or swarm_key
    owner_task_id = _session_owner_task(sess)
    if worker_context is not None:
        if (resume_task is not None or owner_task_id != worker_context.claim.task_id
                or conv_id != worker_context.claim.payload.get('conversationId')
                or worker_context.principal.require_owner(context='durable swarm host') != owner_user_id):
            return False
    elif resume_task is None and owner_task_id.startswith(_DURABLE_ROOT_PREFIX):
        if _owning_job_unfinished(owner_task_id, user_id=owner_user_id):
            return False

    from lib.swarm import persistence
    from ._sql_lifecycle import admit_continue, continue_source_snapshot, matches_scope, require_current_run
    source_snapshot = continue_source_snapshot(sess, resume_task) if resume_task is not None else sess
    if resume_task is not None:
        from lib.swarm.restart_recovery import continue_recovery_allowed
        from lib.tasks_pkg.manager import task_user_id
        allowed = (task_user_id(resume_task) == owner_user_id
                   and continue_recovery_allowed(source_snapshot, resume_task, user_id=owner_user_id))
    else:
        allowed = _recovery_allowed(sess, user_id=owner_user_id)
    if not allowed:
        return False

    sql_identity, row = None, None
    if isinstance(sess, persistence.SqlSessionSnapshot):
        sql_identity = persistence.run_identity(swarm_key, sess)
        if resume_task is not None and not matches_scope(
                sql_identity, resume_task, resume_task.get('projectPath') or '', owner=owner_user_id):
            return False
        row = persistence.load_session(swarm_key, include_agents=False, required=True, identity=sql_identity)
        if row is None or row != {k: v for k, v in sess.items() if k != 'agents'}:
            return False

    config = deepcopy(config)
    if 'native_execution_required' in config and type(config['native_execution_required']) is not bool:
        raise ValueError('Invalid durable native delegation binding')
    if config.get('native_execution_required') and _exec_rust(
        "check_native_actor_checkpoints_needed",
        specs=[{"id": s.id, "retained_agent_id": s.retained_agent_id or ""} for s in specs],
        agents=list(sess.get('agents') or []), is_continue=resume_task is not None,
    ):
        if resume_task is not None:
            from lib.error_envelope import make_envelope
            resume_task['_executionActualsComplete'] = resume_task['_checkpointUsageComplete'] = False
            err = RuntimeError('Native delegated recovery requires acknowledged actor checkpoints; no worker resumed')
            err._user_message = make_envelope('execution_token_usage_unknown',
                                              source='swarm-recovery', detail=str(err), retryable=False)
            raise err
        return False

    execution_context, execution_parent = {}, resume_task
    all_tools = [] if resume_task is not None else _rebuild_tool_list(config)
    if resume_task is not None:
        from lib.tasks_pkg.child_invocation import snapshot_conversation_child_policy
        from lib.tasks_pkg.delegate_mode import delegation_policy_view
        from lib.tool_input_repair import RENAMED_TOOL_NAMES
        from lib.tools.contracts import tool_schema_name
        chk = _life_rust("validate_continue_tool_receipt",
                         names=(config.get('parent_cfg') or {}).get('_swarmToolNames'),
                         renamed=dict(RENAMED_TOOL_NAMES))
        if not chk.get("ok"):
            raise RuntimeError(chk.get("message") or 'Swarm restart has no original tool-authority receipt')
        original_names = set(chk["names"])
        policy_view = delegation_policy_view(resume_task)
        current_catalog = policy_view.get('_executable_tool_catalog')
        if current_catalog is None:
            current_catalog = tool_list or []
        execution_parent = _continue_execution_parent(config, resume_task)
        all_tools = [t for t in current_catalog if tool_schema_name(t) in original_names]
        original, current_cfg = config.get('parent_cfg') or {}, policy_view.get('config') or {}
        config['model'] = (resume_task.get('config') or {}).get('model') or resume_task.get('model') or config.get('model')
        config['thinking_enabled'] = current_cfg.get('thinkingEnabled')
        policy = execution_parent.get('_workspaceRootPolicy') or {}
        config['project_path'] = str(policy.get('primaryPath') or resume_task.get('projectPath')
                                     or current_cfg.get('projectPath') or '')
        child_policy = snapshot_conversation_child_policy(
            {**policy_view, 'config': {**current_cfg, '_executableToolCatalog': all_tools}},
            model=config['model'], tools=all_tools, project_path=config['project_path'],
            thinking_enabled=config['thinking_enabled'])
        config['parent_cfg'] = _exec_rust(
            "build_continue_parent_cfg",
            original={k: v for k, v in original.items() if k.startswith('_swarm')},
            child_policy_cfg=child_policy['config'], child_conv_policy=child_policy['conversation_tool_policy'],
            workspace_policy=policy, resume_task_id=str(resume_task['id']),
            resume_attempt_id=(resume_task.get('config') or {}).get('_attemptId'),
        )
        config['search_mode'] = current_cfg.get('searchMode', 'multi')
    else:
        try:
            execution_context = _restore_execution_context(config)
            if execution_context and not isinstance(config.get('tool_catalog'), list):
                raise ValueError('Isolated swarm has no durable tool catalog')
            principal_payload = config.get('principal_context')
            if principal_payload is not None:
                if not isinstance(principal_payload, dict):
                    raise ValueError('Invalid durable swarm principal')
                principal = PrincipalContext.from_payload(principal_payload)
                if principal.require_owner(context='durable swarm principal') != owner_user_id:
                    raise ValueError('Durable swarm principal owner does not match session')
                execution_context['_principalContext'] = principal.to_payload()
            elif execution_context:
                raise ValueError('Isolated swarm has no durable principal snapshot')
        except ValueError as error:
            logger.warning('[Swarm:%s] restart workspace authority unavailable: %s', swarm_key, error)
            return False
        if worker_context is not None:
            recorded = execution_context.get('_principalContext')
            if recorded is not None and PrincipalContext.from_payload(recorded) != worker_context.principal:
                return False
            execution_context['_principalContext'] = worker_context.principal.to_payload()
        if '_principalContext' not in execution_context:
            config.setdefault('parent_cfg', {})['_principalContext'] = PrincipalContext.user(
                subject_id=f'swarm-recovery:{task_id}', owner_user_id=owner_user_id,
                tenant_id=(config.get('parent_cfg') or {}).get('_tenant_id'))
        from lib.tasks_pkg.requirement_source import restore_requirement_source
        parent_cfg = config.get('parent_cfg') or {}
        principal = execution_context.get('_principalContext') or parent_cfg['_principalContext']
        if not isinstance(principal, PrincipalContext):
            principal = PrincipalContext.from_payload(principal)
        built_parent = _life_rust(
            "build_startup_execution_parent",
            task_id=task_id, conv_id=conv_id, owner_user_id=owner_user_id,
            principal_tenant=principal.tenant_id, principal_payload=principal.to_payload(),
            parent_cfg={k: v for k, v in parent_cfg.items() if k != '_principalContext'},
            execution_context=execution_context,
            worker_claim_task_id=worker_context.claim.task_id if worker_context is not None else None,
            has_config_req_source='requirement_source' in config,
            config_req_source=config.get('requirement_source'),
        )
        execution_parent = built_parent["parent"]
        execution_parent['config'] = parent_cfg
        if worker_context is not None:
            execution_parent['_conversationWorkerContext'] = worker_context
        if built_parent["requirement_source"] is not None:
            restore_requirement_source(execution_parent, built_parent["requirement_source"])

    def _emit(ev: dict):
        if conv_id:
            try:
                from lib.agent_core.push import push_event
                push_event('swarm', conv_id, {**ev, 'swarmId': task_id}, user_id=owner_user_id)
            except Exception as e:
                logger.debug('[Swarm:%s] rehydrate push mirror failed: %s', swarm_key, e)

    if sql_identity is None or resume_task is None:
        agent_inbox.untombstone(swarm_key)

    def _on_settled(k=swarm_key, owner=owner_user_id,
                    source=(config.get('parent_cfg') or {}).get('_swarmContinuationSource') or task_id):
        import lib.swarm.integration as _pkg
        writer = {'expected_writer': (session.task_id, session._checkpoint_writer_epoch)} if sql_identity else {}
        return _pkg._maybe_autocontinue(k, owner, source_id=source, **writer)

    from lib.swarm.integration._tools import _child_usage_rollup
    on_agent_usage = _child_usage_rollup(resume_task) if resume_task is not None else None

    def recovery_still_allowed():
        if resume_task is not None:
            return continue_recovery_allowed(source_snapshot, resume_task, user_id=owner_user_id,
                                             allow_parent_completion=True)
        if worker_context is not None and (worker_context.cancellation_requested or worker_context.authority_lost):
            return False
        return _recovery_allowed(sess, user_id=owner_user_id)

    continuation_task = resume_task
    if sql_identity is not None and resume_task is None and sess.get('checkpoint_writer_epoch', 0):
        parent = sess['config'].get('parent_cfg') or {}
        continuation_task = {'id': parent['_swarmParentTaskId'], 'config': {
            '_turnId': parent['_swarmParentTurnId'], '_attemptId': parent['_swarmParentAttemptId']}}

    def before_agent_admission():
        if sql_identity is not None and continuation_task is not None:
            admit_continue(sql_identity, continuation_task, 'worker_start', session._checkpoint_writer_epoch)
        if not recovery_still_allowed():
            from lib.llm.llm_errors import AbortedError
            raise AbortedError('Durable recovery authority cancelled before worker admission')
        if sql_identity is not None and continuation_task is None:
            require_current_run(sql_identity, managed=False, checkpoint_writer_epoch=session._checkpoint_writer_epoch)

    if resume_task is not None:
        from lib.swarm.master import _retained_assignment_proxy, bind_assignment_context
        for spec in specs:
            if spec.retained_execution_context is None:
                continue
            _, assignment = _retained_assignment_proxy(spec, execution_parent)
            names = {RENAMED_TOOL_NAMES.get(tool_schema_name(t), tool_schema_name(t)) for t in assignment['tools']}
            selected = [t for t in current_catalog if tool_schema_name(t) in names]
            assignment_parent = execution_parent
            if assignment['execution_context'].get('_workspaceExecution'):
                assignment_parent = _continue_execution_parent({
                    'workspace_execution_context': {'schema': 1, **assignment['execution_context']},
                    'project_path': assignment['project_path'],
                }, resume_task)
            bind_assignment_context(
                spec, parent_task=assignment_parent, parent_config=resume_task.get('config') or {},
                all_tools=selected, model=config['model'],
                project_path=str((assignment_parent.get('_workspaceRootPolicy') or {}).get('primaryPath')
                                 or config['project_path']),
                thinking_enabled=config['thinking_enabled'],
                abort_check=lambda: bool(resume_task.get('aborted')), on_agent_usage=on_agent_usage,
            )

    session = MasterOrchestrator(
        task_id=task_id, conv_id=conv_id, user_id=owner_user_id, specs=specs,
        project_path=config.get('project_path', '') or '', model=config.get('model', '') or '',
        thinking_enabled=config.get('thinking_enabled'),
        search_mode=config.get('search_mode') or config.get('searchMode', 'multi'),
        on_progress=_emit, abort_check=(lambda: bool(resume_task.get('aborted'))) if resume_task is not None else None,
        all_tools=all_tools, max_parallel=config.get('max_parallel', 8),
        max_retries=config.get('max_retries', 1), output_dir=_resolve_output_dir(task_id),
        parent_config=config.get('parent_cfg', {}), parent_task=execution_parent,
        on_agent_usage=on_agent_usage, before_agent_admission=before_agent_admission,
        inbox_key=swarm_key, on_settled=_on_settled,
    )
    if sql_identity is not None:
        session._sql_run_identity = sql_identity
        session._checkpoint_writer_epoch = sess.get('checkpoint_writer_epoch', 0)
    if not recovery_still_allowed():
        return False

    published, durable_config = False, None
    try:
        from lib.swarm.integration._state import add_session_alias, reserve_session
        with reserve_session(swarm_key):
            if resume_task is not None:
                from lib.swarm.integration._config import _persist_config
                durable_config = _persist_config(
                    config, config['model'], config['thinking_enabled'], config['project_path'],
                    config['parent_cfg'], user_id=owner_user_id, parent_task=execution_parent,
                    tool_catalog=all_tools)
                if sql_identity is None:
                    persistence.save_session(swarm_key, conv_id=conv_id, task_id=task_id,
                                             specs=[s.to_dict() for s in specs], required=True, config=durable_config)
                else:
                    durable_config['parent_cfg'].update(
                        canonicalProjectPath=sql_identity['project_path'], _tenant_id=sql_identity['tenant_id'])
                    session._checkpoint_writer_epoch = persistence.rebind_continue(
                        sql_identity, sess, durable_config, resume_task)
                if not continue_recovery_allowed(source_snapshot, resume_task, user_id=owner_user_id):
                    session.abort()
                    return False
            _set_session(swarm_key, session, task_id=task_id, reserved=True)
            published = True
            if not recovery_still_allowed():
                session.abort()
                _remove_session(swarm_key, preserve_durable=True)
                return False
            if resume_task is not None:
                add_session_alias(resume_task['id'], swarm_key)
                if not continue_recovery_allowed(source_snapshot, resume_task, user_id=owner_user_id):
                    session.abort()
                    _remove_session(swarm_key, preserve_durable=True)
                    return False
            if sql_identity is not None:
                current = persistence.load_session(swarm_key, required=True, include_agents=False, identity=sql_identity)
                if (not _life_rust(
                    "check_sql_session_current", current=current, row=row,
                    is_continue=resume_task is not None, durable_config=durable_config,
                    expected_epoch=int(session._checkpoint_writer_epoch),
                ) or not recovery_still_allowed()):
                    session.abort()
                    _remove_session(swarm_key, expected=session, preserve_durable=True)
                    return False
                receipt = persistence.read_lifecycle(sql_identity)
                if receipt is not None and receipt.get('disposition') is not None:
                    _remove_session(swarm_key, expected=session, preserve_durable=True)
                    return False
            if resume_task is not None:
                if sql_identity is None:
                    session.rehydrate_in_background(sess.get('agents') or [], resume_parent_stop=True)
                else:
                    admit_continue(sql_identity, resume_task, 'restore', session._checkpoint_writer_epoch)
                    agent_inbox.clear(swarm_key, modes=['swarm-update'])
                    agent_inbox.untombstone(swarm_key)
                    session.rehydrate_in_background(
                        sess.get('agents') or [], resume_parent_stop=True,
                        before_enqueue=lambda _: admit_continue(
                            sql_identity, resume_task, 'enqueue', session._checkpoint_writer_epoch))
            else:
                session.rehydrate_in_background(sess.get('agents') or [])
    except Exception as e:
        logger.error('[Swarm:%s] activation failed: %s', swarm_key, e, exc_info=True)
        if resume_task is not None and resume_task.get('aborted'):
            session.abort()
        else:
            from lib.swarm.scheduler import SwarmExecutorHandoffError
            (session.suspend_after_handoff_refusal if isinstance(e, SwarmExecutorHandoffError)
             else session.suspend_for_restart)()
        if (scheduler := getattr(session, '_scheduler', None)) is not None:
            scheduler.shutdown(require_quiescence=True)
        if published:
            _remove_session(swarm_key, preserve_durable=True)
        session.finish_failed_activation()
        if sql_identity is None and resume_task is not None and not resume_task.get('aborted'):
            rollback = _life_rust(
                "build_rollback_config", sess_config=sess['config'],
                attempt_id=resume_task['config']['_attemptId'], task_id=resume_task['id'],
            )
            persistence.save_session(swarm_key, conv_id=conv_id, task_id=task_id,
                                     specs=[s.to_dict() for s in specs], required=True, config=rollback)
        raise RuntimeError(f'Swarm checkpoint recovery failed; evidence retained: {e}') from e
    return True


def resume_swarm_for_continue(task: dict, tool_list: list) -> bool:
    cfg = task.get('config') or {}
    if cfg.get('_turnOperation') not in ('continue', 'checkpoint_resume'):
        return False
    from lib.swarm import persistence
    from lib.swarm.integration._config import swarm_key_for
    from lib.swarm.restart_recovery import continue_recovery_allowed, recovery_lock
    from lib.tasks_pkg.manager import task_user_id
    from ._sql_lifecycle import continue_source_snapshot, matches_scope
    key = swarm_key_for(task)

    def load_scoped():
        owner = task_user_id(task)
        header, identity = None, None
        if persistence.uses_sql_lifecycle():
            header = persistence.load_session(key, required=True, include_agents=False)
            if header is None or (header.get('config') or {}).get('user_id') != owner:
                return None
            identity = persistence.run_identity(key, header)
            if not matches_scope(identity, task, task.get('projectPath') or '', owner=owner):
                return None
        try:
            sess = persistence.load_session(key, required=True, identity=identity)
            if sess is not None and continue_recovery_allowed(continue_source_snapshot(sess, task), task, user_id=owner):
                return sess
            return None
        except Exception as error:
            if header is not None:
                _record_sql_activation_failure(persistence.SqlSessionSnapshot(header), task, error)
            raise

    with recovery_lock(key):
        live = _get_session(key)
        sess = load_scoped()
        if sess is None:
            return False
        if live is not None:
            if not (getattr(live, '_aborted', False) or getattr(live, 'is_restart_suspended', False)):
                return False
            driver = getattr(live, '_driver_thread', None)
            deadline = time.monotonic() + 30.0
            while driver is not None and driver.is_alive():
                if task.get('aborted'):
                    return False
                if time.monotonic() >= deadline:
                    raise RuntimeError('Stopped swarm is still draining; recovery was not launched')
                driver.join(timeout=0.1)
            scheduler = getattr(live, '_scheduler', None)
            if scheduler is not None and scheduler.running_count:
                raise RuntimeError('Stopped swarm still has live workers; recovery was not launched')
            sess = load_scoped()
            if sess is None:
                return False
            _remove_session(key, preserve_durable=True)
        return _rehydrate_one(sess, resume_task=task, tool_list=tool_list)


def rehydrate_swarms_on_startup() -> int:
    from lib.swarm import persistence
    keys = persistence.list_resumable_session_keys()
    resumed, transient_failure = 0, None
    for key in keys:
        if _get_session(key) is not None:
            continue
        try:
            sess = persistence.load_session(key, required=True)
        except Exception as e:
            if getattr(e, 'retryable', None) is True:
                transient_failure = transient_failure or e
            else:
                logger.error('[Swarm:%s] retained session unreadable: %s', key, e)
            continue
        if sess is None:
            continue
        try:
            if _rehydrate_one(sess):
                resumed += 1
        except Exception as e:
            logger.error('[Swarm] rehydrate of %s failed: %s', key, e, exc_info=True)
    if transient_failure is not None:
        raise transient_failure
    return resumed
