"""Scheduler tools for project roles: a Worker, a Coordinator, the Global Router.

Pure validation, governance checks, idempotency matching, and response
rendering execute in Rust (``tofu-scheduler-cli``); live manager calls, audit
logging, and owner-delegation gate transitions live here.
"""
from __future__ import annotations

from datetime import datetime

from lib.log import audit_log, get_logger
from lib.scheduler._rust_bridge import call as _rust_call
from lib.scheduler.authority import (
    SchedulerActor, SchedulerRefused, _same_project, agent_task_id, controls, creator_fields,
    encode_grant, project_grant, project_wake_task_id, read_grant, row_scope,
)
from lib.scheduler.tool_defs import PROJECT_WAKE_TYPE, ROLE_CODE_TASK_TYPES

logger = get_logger(__name__)

_DELEGATION_SCOPE = 'scheduler'


def failed_text(text: str):
    """A scheduler result carrying the failed execution verdict, so it never reads done."""
    from lib.tools.result_value import TrustedResultText, capture_result
    return TrustedResultText(text, canonical=capture_result(text, execution_status='error'))


def _manager():
    from lib.scheduler.manager import get_scheduler
    return get_scheduler()


def _audit(event: str, actor: SchedulerActor, *, action: str, task_id: str = '', scope: str = '',
           row: dict | None = None, **fields) -> None:
    audit_log(event, action=action, role=actor.role, owner_user_id=actor.owner, tenant_id=actor.tenant,
              conversation=actor.conversation_id, turn=actor.turn_id or '',
              assignment=actor.assignment_id or '', project=actor.project_path or '',
              task_id=task_id, row_scope=scope, **creator_fields(row), **fields)


def execute_role_scheduler_tool(actor: SchedulerActor, fn_name: str, fn_args: dict, *, task: dict):
    action = str(fn_args.get('action') or ('create' if fn_name == 'schedule_create' else 'list'))
    try:
        if fn_name == 'schedule_list':
            return _list(actor, fn_args)
        if fn_name == 'schedule_create':
            return _create(actor, fn_args)
        if fn_name == 'schedule_manage':
            return _manage(actor, fn_args, task)
        raise SchedulerRefused('scheduler_tool_unavailable',
                               f'{fn_name} is not available to a {actor.role}: project roles schedule '
                               'with schedule_create.')
    except (SchedulerRefused, PermissionError, ValueError) as refusal:
        code = getattr(refusal, 'code', None)
        code = code if isinstance(code, str) else (
            'scheduler_invalid_argument' if isinstance(refusal, ValueError) else 'scheduler_refused')
        _audit('scheduled_task_refused', actor, action=action, task_id=str(fn_args.get('task_id') or ''),
               code=code, detail=str(refusal)[:300])
        return failed_text(f'Error: {refusal} Nothing changed. (code: {code})')


def _list(actor: SchedulerActor, arguments: dict) -> str:
    tasks = _manager().list_tasks(user_id=actor.owner,
                                  include_disabled=bool(arguments.get('include_disabled', False)))
    controlled_flags = [
        controls(actor, row) if row_scope(row) == 'project' else False
        for row in tasks
    ]
    return str(_rust_call('executor.format_role_list', {
        'tasks': tasks,
        'controlled_flags': controlled_flags,
    }))


def attribution_lines(row: dict) -> list[str]:
    """How a listing shows an agent-created row: type, creator, purpose, creator state."""
    return list(_rust_call('executor.attribution_lines', {'row': row}))


def _same_task(row: dict, stored: dict | None, *, name, schedule, grant, command) -> bool:
    return bool(_rust_call('executor.role_same_task', {
        'row': row,
        'stored': stored,
        'name': name,
        'schedule': schedule,
        'grant': grant,
        'command': command,
    }))


def _create(actor: SchedulerActor, arguments: dict) -> str:
    safe_args = {
        k: arguments[k]
        for k in ('name', 'schedule', 'purpose', 'idempotency_key', 'task_type', 'command', 'max_runtime')
        if k in arguments
    }
    plan = _rust_call('executor.validate_role_create', {
        'actor_role': actor.role,
        'actor_code_execution': bool(actor.code_execution),
        'arguments': safe_args,
    })
    name = plan['name']
    schedule = plan['schedule']
    purpose = plan['purpose']
    key = plan['idempotency_key']
    task_type = plan['task_type']
    command = plan['command']
    max_runtime = int(plan['max_runtime'])

    manager = _manager()
    if task_type == PROJECT_WAKE_TYPE:
        grant = project_grant(actor, purpose)
        task_id = project_wake_task_id(actor.owner, actor.conversation_id, key)

        def create():
            return manager.create_task(
                name, schedule, encode_grant(grant), principal=actor.project_row_creation_principal(),
                task_type=PROJECT_WAKE_TYPE, description=purpose, target_conv_id=actor.coordinator_id,
                source_conv_id=actor.conversation_id, task_id=task_id)
    else:
        workspace = actor.project_path if task_type in ROLE_CODE_TASK_TYPES else None
        grant = project_grant(actor, purpose, workspace=workspace)
        task_id = agent_task_id(actor.owner, actor.conversation_id, key)

        def create():
            return manager.create_task(
                name, schedule, command, principal=actor.project_row_creation_principal(), task_type=task_type,
                description=purpose, max_runtime=max_runtime, source_conv_id=actor.conversation_id,
                creator_grant=grant, task_id=task_id)

    row = manager.get_task(task_id, user_id=actor.owner)
    created = row is None
    if created:
        try:
            row = create()
        except ValueError:
            raise
        except Exception:
            row = manager.get_task(task_id, user_id=actor.owner)
            if row is None:
                raise
            created = False
    if not created and not _same_task(row, read_grant(row), name=name, schedule=schedule, grant=grant,
                                      command=command):
        raise SchedulerRefused('scheduler_idempotency_conflict',
                               f'idempotency_key {key!r} already names task {task_id} with a different '
                               'name, schedule, command or purpose. Use a new idempotency_key for a different '
                               f'task, or change this one with schedule_manage(action="update", '
                               f'task_id="{task_id}").')
    _audit('scheduled_task_controlled', actor, action='create', task_id=task_id, scope='project', row=row,
           outcome='created' if created else 'replayed')
    return str(_rust_call('executor.format_role_create', {
        'created': created,
        'task_type': task_type,
        'task_id': task_id,
        'row': row,
        'actor_role': actor.role,
        'actor_coordinator_id': actor.coordinator_id or '',
        'actor_project_path': actor.project_path or '',
        'workspace': grant.get('workspace'),
    }))


def _manage(actor: SchedulerActor, arguments: dict, task: dict) -> str:
    action, task_id = _rust_call('executor.validate_role_manage_action', {
        'arguments': {k: arguments[k] for k in ('action', 'task_id') if k in arguments},
    })
    manager = _manager()
    row = manager.get_task(task_id, user_id=actor.owner)
    if row is None:
        raise SchedulerRefused('scheduler_task_not_found', _not_found(task_id))
    if arguments.get('owner_delegation') is not None:
        return _delegated(actor, task, row, action, arguments)
    if action == 'log':
        history = manager.get_task_history(task_id, user_id=actor.owner, limit=20)
        return str(_rust_call('executor.format_role_log', {'task_id': task_id, 'history': history}))

    same_project: bool | None = None
    if actor.role != 'router':
        existing_grant = read_grant(row)
        if existing_grant is not None:
            same_project = _same_project(existing_grant.get('projectPath'), actor.project_path)
    checked = _rust_call('executor.validate_role_manage_control', {
        'actor_role': actor.role,
        'actor_project_path': actor.project_path,
        'actor_assignment_id': actor.assignment_id,
        'actor_code_execution': bool(actor.code_execution),
        'action': action,
        'task_id': task_id,
        'row': row,
        'same_project': same_project,
    })
    grant = checked['grant']
    scope = checked['scope']

    if action in ('disable', 'enable'):
        changed = manager.update_task(task_id, user_id=actor.owner, enabled=action == 'enable')
        outcome = f'Task {task_id} {"resumed" if action == "enable" else "paused"}.'
    elif action == 'delete':
        changed = manager.delete_task(task_id, user_id=actor.owner)
        outcome = f'Task {task_id} cancelled.'
    elif action == 'run':
        success, result = manager.run_task_now(task_id, user_id=actor.owner)
        changed = success is not None
        if changed and not success:
            _audit('scheduled_task_controlled', actor, action=action, task_id=task_id, scope=scope, row=row,
                   outcome='failed')
            return failed_text(f'Error: task {task_id} ran and failed: {result[:2000]}')
        outcome = f'Task {task_id} fired now: {result[:2000]}'
    else:
        updates = arguments.get('updates')
        _rust_call('executor.validate_role_update', {
            'updates': updates,
            'row': row,
            'grant': grant,
            'now_iso': datetime.now().isoformat(),
        })
        changed = manager.update_task(task_id, user_id=actor.owner, **updates)
        outcome = f'Task {task_id} updated: {", ".join(updates)}.'
    if not changed:
        raise SchedulerRefused('scheduler_task_not_found', _not_found(task_id))
    _audit('scheduled_task_controlled', actor, action=action, task_id=task_id, scope=scope, row=row,
           outcome='applied')
    return outcome


def _not_found(task_id: str) -> str:
    return f'Task {task_id} not found; schedule_list shows the tasks and their IDs.'


def _delegated(actor: SchedulerActor, task: dict, row: dict, action: str, arguments: dict) -> str:
    """Pause or resume an owner, service or system row under the owner's delegation (ROUTER.md R9)."""
    pre = _rust_call('executor.validate_role_delegated_precheck', {
        'actor_role': actor.role,
        'row': row,
        'action': action,
        'arguments': {'idempotency_key': arguments.get('idempotency_key')},
    })
    scope = pre['scope']
    key = pre['idempotency_key']

    from lib import lifecycle_approval as gate
    from lib.router.contract import validate
    from lib.router.owner_delegation import resolve_trigger, router_requester
    authority = validate(dict(arguments['owner_delegation']), 'ownerDelegationAuthority')
    owner, requester = actor.owner, router_requester(task, actor.scope)
    target = {'kind': 'scheduled_task', 'taskId': row['id'], 'taskScope': scope, 'action': action}
    prior = gate.delegated_action(owner, gate.delegated_action_id(owner, requester, _DELEGATION_SCOPE, key))
    if prior is not None:
        if prior['status'] != 'completed':
            raise SchedulerRefused(prior.get('code') or 'scheduler_delegation_replayed',
                                   f'This idempotency_key already ended {prior["status"]} '
                                   f'({prior.get("detail") or "no detail"}).')
        return f'Already done under the owner\u2019s delegation (record {prior["id"]}); nothing changed.'
    gate.check_delegation(owner, requester, _DELEGATION_SCOPE)
    try:
        trigger = resolve_trigger(task, actor.scope, authority)
    except gate.DelegationRefused as refusal:
        gate.record_delegated_refusal(owner, requester, scope=_DELEGATION_SCOPE, reason=authority['reason'],
                                      trigger=None, target=target, code=refusal.code, detail=str(refusal))
        raise
    record, replayed = gate.begin_delegated_action(owner, requester, scope=_DELEGATION_SCOPE, key=key,
                                                   reason=authority['reason'], trigger=trigger, target=target)
    if replayed:
        return f'Already recorded under the owner\u2019s delegation (record {record["id"]}); nothing changed.'
    try:
        changed = _manager().update_task(row['id'], user_id=owner, enabled=action == 'enable')
    except Exception as error:
        gate.settle_delegated_action(owner, record['id'], status='failed', code=type(error).__name__,
                                     detail=str(error))
        raise
    if not changed:
        gate.settle_delegated_action(owner, record['id'], status='failed', code='scheduler_task_not_found',
                                     detail=f'Task {row["id"]} was gone')
        raise SchedulerRefused('scheduler_task_not_found', _not_found(row['id']))
    gate.settle_delegated_action(owner, record['id'], status='completed')
    _audit('scheduled_task_controlled', actor, action=action, task_id=row['id'], scope=scope,
           outcome='applied', delegated_action=record['id'])
    return (f'Task {row["id"]} {"resumed" if action == "enable" else "paused"} under the owner\u2019s '
            f'delegation; audit record {record["id"]}.')


__all__ = ['attribution_lines', 'execute_role_scheduler_tool', 'failed_text']
