"""lib/scheduler/executor — Tool execution handlers for scheduler commands.

Validation and response rendering execute in Rust (``tofu-scheduler-cli``);
this module handles owner principal binding and live manager/adapter calls.
"""

from __future__ import annotations

from datetime import datetime

from lib.conversation_sync.execution_identity import ManualDetectAdmission
from lib.identity import PrincipalContext
from lib.log import get_logger
from lib.scheduler._rust_bridge import call as _rust_call
from lib.scheduler.executor._await import _execute_await_task
from lib.scheduler.executor._common import _coerce_int_arg as _coerce_int_arg
from lib.scheduler.executor._timer import (
    _execute_timer_create,
    _execute_timer_manage,
)
from lib.scheduler.manager import get_scheduler

logger = get_logger(__name__)

_OWNER_CREATE_KEYS = (
    'name', 'schedule', 'command', 'task_type', 'description', 'max_runtime',
    'condition_command', 'condition_regex', 'target_conv_id', '_source_conv_id',
    'tools_config', 'max_executions', 'expires_at',
)


def execute_scheduler_tool(fn_name, fn_args, *, principal: PrincipalContext | None = None,
                           manual_detect_admission: ManualDetectAdmission | None = None, caller_shutdown=None):
    """Execute a scheduler tool call of the owner's own conversation."""
    result = _execute_owner_scheduler_tool(
        fn_name, fn_args, invocation_principal=principal,
        manual_detect_admission=manual_detect_admission, caller_shutdown=caller_shutdown)
    if isinstance(result, str) and result.startswith('Error:'):
        from lib.scheduler.executor._roles import failed_text
        return failed_text(result)
    return result


def _execute_owner_scheduler_tool(fn_name, fn_args, *, invocation_principal=None,
                                  manual_detect_admission=None, caller_shutdown=None):
    mgr = get_scheduler()
    try:
        user_id = int(fn_args.get('_user_id'))
    except (TypeError, ValueError):
        return 'Error: Scheduler tools require an authenticated owner.'
    if user_id < 1:
        return 'Error: Scheduler tools require an authenticated owner.'
    principal = PrincipalContext.user(
        subject_id=f'scheduler-tool:user:{user_id}',
        owner_user_id=user_id,
        scopes={'agents:scheduler'},
    )

    if fn_name == 'schedule_create':
        try:
            safe_args = {k: fn_args[k] for k in _OWNER_CREATE_KEYS if k in fn_args}
            validated = _rust_call('executor.validate_owner_create', {'fn_args': safe_args})
            if not validated.get('ok'):
                return str(validated['error_text'])
            data = validated['data']
            task = mgr.create_task(principal=principal, **data['create_kwargs'])
            return str(_rust_call('executor.format_owner_create', {
                'task': task,
                'task_type': data['task_type'],
                'target_conv_id': data['target_conv_id'],
                'max_executions': int(fn_args.get('max_executions', 0) or 0),
                'expires_at': str(fn_args.get('expires_at', '') or ''),
                'now_iso': datetime.now().isoformat(),
            }))
        except ValueError as e:
            logger.warning('[Scheduler] schedule_create validation failed: %s', e, exc_info=True)
            return f'Error: {e}'

    elif fn_name == 'schedule_list':
        tasks = mgr.list_tasks(
            user_id=user_id,
            include_disabled=fn_args.get('include_disabled', False))
        return str(_rust_call('executor.format_owner_list', {'tasks': tasks}))

    elif fn_name == 'schedule_manage':
        action = fn_args['action']
        task_id = fn_args.get('task_id', '')

        if action == 'log':
            log = mgr.get_execution_log(
                user_id=user_id, limit=fn_args.get('limit', 20))
            return str(_rust_call('executor.format_owner_log', {'entries': log}))

        if not task_id:
            return 'Error: task_id is required for this action'

        if action == 'run':
            success, result = _run_owner_task_now(
                mgr, task_id, user_id, invocation_principal, manual_detect_admission, caller_shutdown)
            if success is None:
                return f'Error: Task {task_id} not found'
            status = 'OK' if success else 'FAIL'
            return f'[{status}] Task executed:\n{result[:5000]}'

        elif action in ('enable', 'disable', 'delete'):
            changed = mgr.control_task(task_id, user_id=user_id, action=action, via='tool')
            return (f'Task {task_id} {action}d' if changed
                    else 'Error: Task not found')

        elif action == 'update':
            updates = fn_args.get('updates', {})
            check = _rust_call('executor.validate_owner_update', {'updates': updates})
            if not check.get('ok'):
                return str(check['error_text'])
            try:
                changed = mgr.update_task(task_id, user_id=user_id, **updates)
            except ValueError as e:
                logger.warning('[Scheduler] schedule_manage update validation failed: %s', e, exc_info=True)
                return f'Error: {e}'
            return (f'Task {task_id} updated: {", ".join(updates.keys())}'
                    if changed else 'Error: Task not found')

    elif fn_name == 'await_task':
        return _execute_await_task(fn_args, user_id=user_id)

    elif fn_name == 'timer_create':
        return _execute_timer_create(fn_args)

    elif fn_name == 'timer_manage':
        return _execute_timer_manage(fn_args)

    return f'Error: Unknown scheduler tool: {fn_name}'


__all__ = ['execute_scheduler_tool']


def _run_owner_task_now(manager, task_id, user_id, principal, admission, caller_shutdown=None):
    import os

    if os.environ.get('TOFU_PROCESS_ROLE') == 'execution_shard' and admission is not None:
        row = manager.get_task(task_id, user_id=user_id)
        if row and row['task_type'] == 'provider_probe_daily':
            if row.get('system_key') != 'daily-provider-probe':
                return None, 'Task not found'
            from lib.scheduler.manual_detect_control import run_on_primary
            from lib.tasks_pkg.command_control_transport import CommandControlUnavailable

            try:
                return run_on_primary(admission, task_id, caller_shutdown=caller_shutdown)
            except CommandControlUnavailable:
                return False, 'Scheduler owner unavailable or outcome unconfirmed; not replayed.'
    return manager.run_task_now(task_id, user_id=user_id, principal=principal,
                                manual_detect_admission=admission)
