"""Lifecycle and delegation service for reusable Swarm agents (Rust-backed projections)."""

from __future__ import annotations

import json
import uuid

from lib.log import get_logger
from lib.swarm._rust_bridge import op as _rust_op
from lib.swarm.retained_launch import (
    LaunchOutcome, apply_launch_outcome, classify_launch, launch_lookup,
)
from lib.swarm.retained_repository import (
    RetainedAgentError, RetainedAgentRepository, scope_for,
)

logger = get_logger(__name__)
_msgs = _rust_op("messages")


def _public(value: dict, *, memory: bool = False) -> dict:
    return _msgs("retained_public_view", value=value, memory=bool(memory))


def _require_idle(value: dict) -> None:
    if value.get('state') == 'busy':
        raise RetainedAgentError('This agent is working; wait for its result')


def _repository(task: dict, *, project_path: str, requested_scope: str = ''):
    from lib.tasks_pkg.manager import task_user_id
    if task.get('_transientRuntime') or task.get('_invocationStorageFree'):
        raise RetainedAgentError('Retained agents require durable application storage')
    owner = task_user_id(task)
    scope = scope_for(
        project_path=project_path,
        conversation_id=str(task.get('convId') or ''),
        requested=requested_scope,
    )
    return RetainedAgentRepository(
        owner, tenant_id=str(task.get('_tenant_id') or '')), scope


def complete_assignment(*, user_id: int, tenant_id: str, scope: str,
                        agent_id: str, run_id: str, messages: list,
                        result: dict, task: dict | None = None) -> bool:
    repository = RetainedAgentRepository(user_id, tenant_id=tenant_id,
                                         task=task, cancellable=False)

    class SupersededAssignment(Exception):
        pass

    def finish(value: dict) -> dict:
        res = _msgs(
            "retained_finish_assignment",
            value=value,
            run_id=run_id,
            messages=list(messages),
            result=result,
        )
        if not res.get("ok"):
            raise SupersededAssignment
        return res["value"]

    found = repository.get(scope, agent_id)
    if found is None or found[0].get('run_id') != run_id:
        return False
    try:
        repository.change(scope, agent_id, finish)
    except SupersededAssignment:
        return False
    return True


def _reconcile(repository: RetainedAgentRepository, scope: str, value: dict) -> dict:
    """Complete a lost callback from the durable Swarm checkpoint if settled."""
    if value.get('state') != 'busy' or not value.get('swarm_key'):
        return value
    if value.get('run_launch_state') == 'unknown' and not value.get('run_session_id'):
        return value
    from lib.swarm import persistence
    session = persistence.load_session(str(value['swarm_key']))
    child = _msgs(
        "check_retained_owned_session",
        session=session,
        user_id=repository.user_id,
        tenant_id=repository.tenant_id,
        scope=scope,
        retained_agent_id=str(value.get('id') or ''),
        child_agent_id=str(value.get('run_id') or ''),
        swarm_run_id=str(value.get('run_session_id') or ''),
        conversation_id=str(value.get('run_conversation_id') or ''),
    )
    if isinstance(child, dict) and child.get('status') in {'completed', 'failed', 'cancelled'}:
        complete_assignment(
            user_id=repository.user_id, tenant_id=repository.tenant_id,
            scope=scope, agent_id=value['id'], run_id=value['run_id'],
            messages=child.get('messages') or value.get('messages') or [],
            result=child.get('result') or {'status': child.get('status')},
        )
        found = repository.get(scope, value['id'])
        return found[0] if found else value
    return value


def execute_manage_agents(args: dict, *, task: dict, cfg: dict,
                          all_tools: list, project_path: str,
                          on_event=None, abort_check=None) -> str:
    """Execute one model-visible team operation with a bounded result."""
    try:
        action = str(args.get('action') or '').strip()
        repository, scope = _repository(
            task, project_path=project_path,
            requested_scope=str(args.get('scope') or ''),
        )
        if action == 'list':
            return json.dumps({'agents': [_public(value) for value in repository.list(scope)]},
                              ensure_ascii=False)

        if action == 'create':
            from lib.swarm.registry import resolve_spawnable_role
            role = str(args.get('role') or 'general')
            if resolve_spawnable_role(role) != role:
                raise RetainedAgentError('Unknown agent role')
            created = repository.create(
                scope, role=role,
                name=str(args.get('name') or role),
            )
            return json.dumps({'agent': _public(created)}, ensure_ascii=False)

        if action == 'promote':
            from lib.swarm import persistence
            from lib.swarm.integration._config import swarm_key_for
            from lib.swarm.registry import resolve_spawnable_role
            source_id = str(args.get('source_agent_id') or '')
            session = persistence.load_session(swarm_key_for(task))
            chk = _msgs(
                "retained_validate_promote",
                session=session if isinstance(session, dict) else None,
                user_id=repository.user_id,
                tenant_id=repository.tenant_id,
                source_id=source_id,
            )
            if not chk.get("ok"):
                raise RetainedAgentError(chk.get("message") or 'Promotion rejected')
            pdata = chk["data"]
            role = pdata["role"]
            if resolve_spawnable_role(role) != role:
                raise RetainedAgentError('The source role is no longer available')
            created = repository.create(
                scope, role=role,
                name=str(args.get('name') or role),
                messages=pdata["messages"],
                last_result=pdata["last_result"],
                last_status=pdata["last_status"],
            )
            return json.dumps({'agent': _public(created),
                               'promoted_from': source_id}, ensure_ascii=False)

        agent_id = str(args.get('agent_id') or '')
        if not agent_id:
            raise RetainedAgentError('agent_id is required')
        found = repository.get(scope, agent_id)
        if found is None:
            raise RetainedAgentError('Agent not found in this scope')
        value = _reconcile(repository, scope, found[0])

        if action == 'inspect':
            return json.dumps({'agent': _public(value, memory=True)}, ensure_ascii=False)

        def _apply_transition(current, act, *, abandon=False, run_id='', swarm_key='', conv_id=''):
            res = _msgs(
                "retained_transition",
                current=current,
                transition=act,
                abandon=bool(abandon),
                run_id=run_id,
                swarm_key=swarm_key,
                conv_id=conv_id,
            )
            if not res.get("ok"):
                raise RetainedAgentError(res.get("message") or 'Invalid transition')
            return res["value"]

        if action == 'reset':
            return json.dumps({'agent': _public(repository.change(
                scope, agent_id, lambda cur: _apply_transition(cur, 'reset', abandon=args.get('abandon') is True)))},
                ensure_ascii=False)

        if action in {'archive', 'restore'}:
            return json.dumps({'agent': _public(repository.change(
                scope, agent_id, lambda cur: _apply_transition(cur, action)))},
                ensure_ascii=False)

        if action == 'delete':
            repository.delete(scope, agent_id)
            return json.dumps({'deleted': True, 'agent_id': agent_id})

        if action == 'assign':
            chk = _msgs("retained_validate_assign_args", args=args)
            if not chk.get("ok"):
                raise RetainedAgentError(chk.get("message") or 'Invalid assign arguments')
            parsed = chk["args"]
            run_id = uuid.uuid4().hex[:16]
            from lib.swarm.integration._config import swarm_key_for
            swarm_key = swarm_key_for(task)
            conv_id = str(task.get('convId') or '')
            reserved = repository.change(
                scope, agent_id,
                lambda cur: _apply_transition(cur, 'reserve', run_id=run_id, swarm_key=swarm_key, conv_id=conv_id),
            )
            try:
                from lib.swarm.integration import execute_swarm_tool
                launched = execute_swarm_tool(
                    'spawn_agents', {'agents': [{
                        'id': run_id, 'role': reserved['role'],
                        'objective': parsed['objective'], 'context': parsed['context'],
                        'tools': parsed['tools'], 'max_retries': 0,
                    }]}, task, cfg=cfg, all_tools=all_tools,
                    project_path=project_path, on_event=on_event,
                    abort_check=abort_check,
                    retained_binding={'scope': scope, 'agent_id': agent_id,
                                      'run_id': run_id},
                )
                outcome = classify_launch(launched, run_id=run_id, swarm_key=swarm_key,
                    conversation_id=reserved['run_conversation_id'])
            except Exception as error:
                logger.error('[Swarm] retained agent %s launch outcome unconfirmed',
                             agent_id, exc_info=True)
                outcome = LaunchOutcome('unknown', {'exception_type': type(error).__name__})
            try:
                repository.change(scope, agent_id, lambda current: apply_launch_outcome(
                    current, run_id=run_id, generation=reserved['generation'], outcome=outcome))
            except Exception:
                logger.error('[Swarm] retained agent %s launch outcome not recorded',
                             agent_id, exc_info=True)
                outcome = LaunchOutcome('unknown', outcome.handle)
            return json.dumps(_msgs(
                "retained_format_assign_response",
                outcome_state=outcome.state,
                outcome_handle=outcome.handle,
                agent_id=agent_id,
                agent_name=str(value['name']),
                run_id=run_id,
                swarm_key=swarm_key,
            ), ensure_ascii=False)

        raise RetainedAgentError('Unknown action')
    except RetainedAgentError as error:
        return json.dumps({
            'status': 'error', 'code': 'retained_agent_error',
            'retryable': False, 'next_action': 'Correct the action or inspect the agent.',
            'message': str(error),
        }, ensure_ascii=False)
    except Exception as error:
        from lib.storage.errors import StorageError
        if not isinstance(error, StorageError):
            raise
        return json.dumps({
            'status': 'error', 'code': 'retained_agent_storage_unavailable',
            'retryable': bool(error.retryable),
            'next_action': 'Retry after durable storage is available.',
            'message': 'The agent record could not be committed.',
        }, ensure_ascii=False)


__all__ = ['execute_manage_agents', 'complete_assignment']
