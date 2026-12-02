"""Owner-scoped task scheduling backed by the storage Sidecar and pure-Rust
`tofu-scheduler` engine.

All pure validation, schedule checking, due-task batch evaluation, CRUD payload
shaping, built-in specifications, and result formatting run exclusively in Rust
(`tofu-scheduler-cli`). Python owns only worker threads, storage Sidecar I/O,
and in-process service/process/LLM callbacks.
"""

from __future__ import annotations

import json
import os
import sys
import threading
import time
import uuid
from collections.abc import Callable
from datetime import datetime, timedelta

from lib.conversation_sync.execution_identity import ManualDetectAdmission
from lib.identity import PrincipalContext, require_user_id
from lib.log import audit_log, get_logger, task_log_tag
from lib.scheduler.contract import DUE_CLAIM_INTERVAL_SECONDS
from lib.scheduler.cron import (
    cron_matches as _default_cron_matches,
    scheduled_occurrence,
)
from lib.scheduler.process_runner import run_bounded_process

from ._rust_bridge import call as _rust_call

cron_matches = _default_cron_matches

logger = get_logger(__name__)

_CODE_EXEC_TASK_TYPES = frozenset({'command', 'python'})


def _scheduler_client(*, write: bool = False):
    from lib.storage import get_storage_client
    return get_storage_client(write=write)


def _scheduler_wire_task(task):
    """Keep the historical manager contract (tools_config is JSON text)."""
    task = dict(task)
    if isinstance(task.get('tools_config'), (dict, list)):
        task['tools_config'] = json.dumps(task['tools_config'], ensure_ascii=False)
    return task


def with_attribution(task: dict, *, user_id: int) -> dict:
    """Add an agent-created task's creator, purpose and creator state for the owner's views."""
    from lib.scheduler.authority import attribution, creator_state

    described = attribution(task)
    if described is None:
        return task
    return {**task, **described, 'creator_state': creator_state(int(user_id), task)}


def _claim_column(task: dict) -> str:
    return str(_rust_call('manager.claim_column', {
        'task': {'task_type': task.get('task_type')},
    }))


def _task_owner_user_id(task: dict) -> int:
    return int(_rust_call('manager.task_owner_user_id', {
        'task': {'user_id': task.get('user_id')} if 'user_id' in task else {},
    }))


def _allow_code_exec() -> bool:
    import lib as _lib
    return bool(getattr(_lib, 'SCHEDULER_ALLOW_CODE_EXEC', True))


def _require_agent_command(command) -> None:
    _rust_call('manager.require_agent_command', {'command': str(command or '')})


def _require_code_exec_allowed(task_type) -> None:
    _rust_call('manager.require_code_exec_allowed', {
        'task_type': '' if task_type is None else str(task_type),
        'allow_code_exec': _allow_code_exec(),
    })


def _require_schedulable_type_change(current_type, new_type) -> None:
    _rust_call('manager.require_schedulable_type_change', {
        'current_type': '' if current_type is None else str(current_type),
        'new_type': '' if new_type is None else str(new_type),
        'allow_code_exec': _allow_code_exec(),
    })


def validate_schedule(schedule) -> None:
    """Refuse a malformed/past ``once:`` or a cron matching no date within a year."""
    if not isinstance(schedule, str):
        raise ValueError('Invalid schedule: must be a string')
    _rust_call('manager.validate_schedule', {
        'schedule': schedule,
        'now_iso': datetime.now().isoformat(),
    })


def _task_process_principal(
    task: dict, *, system_scope: str | None = None,
    process_principal: PrincipalContext | None = None,
) -> PrincipalContext:
    owner_user_id = _task_owner_user_id(task)
    tenant_id = process_principal.tenant_id if process_principal is not None else None
    if system_scope is not None:
        return PrincipalContext.system(
            subject_id=f'scheduler.{system_scope}',
            owner_user_id=owner_user_id,
            tenant_id=tenant_id,
            scopes={system_scope},
        )
    return PrincipalContext.user(
        subject_id=f'scheduled-user:{owner_user_id}',
        owner_user_id=owner_user_id,
        tenant_id=tenant_id,
        scopes={'agents:scheduler'},
    )


def _validated_scheduler_process_principal(principal: PrincipalContext) -> PrincipalContext:
    if not isinstance(principal, PrincipalContext):
        raise TypeError('scheduler worker requires PrincipalContext')
    if principal.kind != 'system':
        raise PermissionError('scheduler worker requires a system principal')
    principal.require_scope('scheduler:run')
    return principal


def _application_managed_storage_backups_enabled() -> bool:
    from runtime_guards import resolve_deployment_mode
    try:
        return resolve_deployment_mode() == 'personal'
    except RuntimeError as exc:
        logger.error(
            '[Scheduler] Database backup mode is invalid; disabling '
            'application-managed backups: %s', exc)
        return False


def _storage_backup_timeout_seconds() -> int:
    from runtime_guards import load_deployment_configuration, storage_backup_timeout_seconds
    if load_deployment_configuration().storage_backend == 'tofudb':
        from lib.storage.generated_v2_semantics import NATIVE_ONLINE_BACKUP_RECOVERY_POINT_SECONDS
        return NATIVE_ONLINE_BACKUP_RECOVERY_POINT_SECONDS
    return storage_backup_timeout_seconds()


def _service_router_watchdog_review(task):
    from lib.router.watchdog.review import run_scheduled_review
    return run_scheduled_review(task)


def _service_proactive_digest(task):
    from lib.router.proactive.digest import run_digest
    return run_digest(task)


def _service_router_portfolio_review(task):
    from lib.router.portfolio.review import run_portfolio_review
    return run_portfolio_review(task)


def _service_proactive_quiet_release(task):
    from lib.router.proactive.held import release_held
    _released, summary = release_held(int(task['user_id']))
    return True, summary


def _service_project_wake(task):
    from lib.scheduler.project_wake import run_project_wake
    return run_project_wake(task)


def _service_coordinator_commitment_due(task):
    from lib.conversations.coordinator_commitments import run_commitment_due
    return run_commitment_due(task)


_SERVICE_TASK_HANDLERS = {
    'router_watchdog_review': _service_router_watchdog_review,
    'proactive_digest': _service_proactive_digest,
    'router_portfolio_review': _service_router_portfolio_review,
    'proactive_quiet_release': _service_proactive_quiet_release,
    'project_wake': _service_project_wake,
    'coordinator_commitment_due': _service_coordinator_commitment_due,
}
_SERVICE_META = _rust_call('manager.service_task_metadata', {})
_SERVICE_TASK_FAILURES = dict(_SERVICE_META['failures'])
_SERVICE_TASK_LOG_MESSAGES = dict(_SERVICE_META['log_messages'])


def _dispatch_service_task(task):
    task_type = task['task_type']
    handler = _SERVICE_TASK_HANDLERS.get(task_type)
    if handler is None:
        return False, f'Unknown task type: {task_type}'
    try:
        return handler(task)
    except Exception:
        logger.exception(_SERVICE_TASK_LOG_MESSAGES.get(task_type, f'[Scheduler] {task_type} failed'))
        return False, _SERVICE_TASK_FAILURES.get(task_type, f'{task_type} failed (see logs)')


def _run_daily_report_backfill(
    task: dict, *, process_principal: PrincipalContext | None = None,
) -> tuple[bool, str]:
    try:
        from lib.daily_report import _backfill_yesterday_if_missing
        summary = _backfill_yesterday_if_missing(
            principal=_task_process_principal(
                task, system_scope='reports:maintain', process_principal=process_principal),
        )
        ok, text = _rust_call('manager.daily_report_result', {'summary': summary})
        return bool(ok), str(text)
    except Exception as e:
        logger.error('[Scheduler] daily report backfill failed: %s', e, exc_info=True)
        return False, 'Daily report backfill error (see logs)'


class ScheduledTaskManager:
    """Manages scheduled tasks with database persistence."""

    def __init__(self):
        self._running = False
        self._stop_event = threading.Event()
        self._thread = None
        self._execution_log = []
        self._log_lock = threading.Lock()
        self._maintenance_lock = threading.Lock()
        self._run_threads: dict[str, threading.Thread] = {}
        self._pending_reruns: dict[str, dict] = {}
        self._startup_task_ids: set[str] = set()
        self._process_principal: PrincipalContext | None = None

    def _background_principal(self) -> PrincipalContext:
        principal = getattr(self, '_process_principal', None)
        if not isinstance(principal, PrincipalContext):
            raise RuntimeError('scheduler worker has no process principal')
        return _validated_scheduler_process_principal(principal)

    def _ensure_default_task(
        self,
        *,
        system_key: str,
        name: str,
        schedule: str,
        command: str,
        task_type: str,
        description: str,
        max_runtime: int,
        enabled: bool = True,
        reconcile_enabled: bool = False,
    ) -> tuple[dict, bool]:
        owner_user_id = self._background_principal().require_owner(
            context='built-in scheduler task')
        return self._ensure_keyed_task(
            owner_user_id, system_key=system_key, name=name, schedule=schedule,
            command=command, task_type=task_type, description=description,
            max_runtime=max_runtime, enabled=enabled,
            reconcile_enabled=reconcile_enabled)

    def ensure_owner_task(self, *, principal: PrincipalContext, **definition) -> tuple[dict, bool]:
        if not isinstance(principal, PrincipalContext):
            raise TypeError('keyed task installation requires PrincipalContext')
        owner_user_id = principal.require_owner(context='keyed scheduler task')
        if not principal.has_scope('agents:scheduler'):
            raise PermissionError('keyed task installation requires agents:scheduler scope')
        return self._ensure_keyed_task(owner_user_id, **definition)

    def _ensure_keyed_task(
        self,
        owner_user_id: int,
        *,
        system_key: str,
        name: str,
        schedule: str,
        command: str,
        task_type: str,
        description: str,
        max_runtime: int,
        enabled: bool = True,
        reconcile_enabled: bool = False,
    ) -> tuple[dict, bool]:
        now = datetime.now().isoformat()
        result = _scheduler_client(write=True).command(
            'scheduler.task.ensure',
            {
                'system_key': system_key,
                'task_id': f'system-{owner_user_id}-{system_key}',
                'user_id': owner_user_id,
                'name': name,
                'schedule': schedule,
                'task_type': task_type,
                'command': command,
                'description': description,
                'enabled': bool(enabled),
                'reconcile_enabled': bool(reconcile_enabled),
                'notify_on_failure': True,
                'notify_on_success': False,
                'max_runtime': max_runtime,
                'created_at': now,
                'updated_at': now,
                'tools_config': {},
                'condition_kind': 'llm',
            },
            f'scheduler.ensure:{system_key}:{uuid.uuid4().hex}',
        )
        return _scheduler_wire_task(result['task']), bool(result['created'])

    def _claim_due_task(self, task: dict, now: datetime) -> bool:
        claimant = self.__dict__.setdefault('_claimant_id', uuid.uuid4().hex)
        operation, payload, command_id = _rust_call('manager.claim_request', {
            'task': {'id': task['id'], 'user_id': task['user_id'],
                     'task_type': task.get('task_type', '')},
            'now_text': now.isoformat(),
            'claimant': claimant,
            'minimum_interval': DUE_CLAIM_INTERVAL_SECONDS,
        })
        result = _scheduler_client(write=True).command(operation, payload, command_id)
        return bool(_rust_call('manager.claim_outcome', {'result': result or {}}))

    def create_task(
        self,
        name,
        schedule,
        command,
        *,
        principal: PrincipalContext,
        task_type='command',
        description='',
        notify_on_failure=True,
        notify_on_success=False,
        max_runtime=300,
        target_conv_id='',
        source_conv_id='',
        tools_config=None,
        max_executions=0,
        expires_at='',
        condition_command='',
        condition_regex='',
        task_id=None,
        creator_grant=None,
    ):
        """Create a new scheduled task."""
        if not isinstance(principal, PrincipalContext):
            raise TypeError('scheduled task creation requires PrincipalContext')
        user_id = principal.require_owner(context='scheduled task creation')
        if not principal.has_scope('agents:scheduler'):
            raise PermissionError('scheduled task creation requires agents:scheduler scope')

        task_id = task_id or str(uuid.uuid4())[:12]
        payload = _rust_call('manager.prepare_create_task', {
            'user_id': int(user_id),
            'task_id': str(task_id),
            'name': str(name),
            'schedule': str(schedule),
            'command': str(command or ''),
            'task_type': str(task_type),
            'description': str(description or ''),
            'notify_on_failure': bool(notify_on_failure),
            'notify_on_success': bool(notify_on_success),
            'max_runtime': int(max_runtime),
            'target_conv_id': str(target_conv_id or ''),
            'source_conv_id': str(source_conv_id or ''),
            'tools_config': dict(tools_config or {}),
            'max_executions': int(max_executions),
            'expires_at': str(expires_at or ''),
            'condition_command': str(condition_command or ''),
            'condition_regex': str(condition_regex or ''),
            'creator_grant': creator_grant,
            'allow_code_exec': _allow_code_exec(),
            'now_iso': datetime.now().isoformat(),
        })
        result = _scheduler_client(write=True).command('scheduler.task.create', payload, task_id)
        task = _scheduler_wire_task(result['task'])

        from lib.scheduler.authority import creator_fields
        audit_log(
            'scheduled_task_created',
            task_id=task_id,
            task_type=task_type,
            principal_kind=principal.kind,
            principal_subject_id=principal.subject_id,
            owner_user_id=user_id,
            tenant_id=principal.tenant_id,
            **creator_fields(task),
        )
        logger.info('✅ Created task "%s" (id=%s, type=%s, schedule=%s, target_conv=%s)',
                    name, task_id, task_type, schedule, target_conv_id or 'N/A')
        return task

    def settle_execution(self, execution_task_id, *, user_id, status, now):
        """Atomically settle only records still naming this owner/executor."""
        from lib.storage import StorageError
        try:
            _rust_call('manager.validate_settle_execution', {'status': status, 'now': now})
        except ValueError as exc:
            raise StorageError('database_protocol_error', str(exc)) from exc
        lookup = _scheduler_client().query('scheduler.task.execution_lookup', {
            'user_id': int(user_id), 'execution_task_id': execution_task_id,
        })
        try:
            short_circuit = _rust_call('manager.validate_execution_lookup', {'lookup': lookup})
        except ValueError as exc:
            raise StorageError('database_protocol_error', str(exc)) from exc
        if short_circuit:
            return {'changed': 0}
        return _scheduler_client(write=True).command(
            'scheduler.task.settle_execution',
            {'user_id': int(user_id), 'execution_task_id': execution_task_id,
             'status': status, 'now': now},
            f'scheduler.settle:{user_id}:{execution_task_id}:{uuid.uuid4().hex}',
        )

    def list_tasks(self, *, user_id: int, include_disabled=False):
        """List all tasks with Rust-computed next_run, schedule_human, and attribution."""
        from lib.scheduler.authority import creator_state

        rows = _scheduler_client().query(
            'scheduler.task.list',
            {'user_id': int(user_id), 'limit': 0, 'enabled_only': not include_disabled},
        )
        rows = [_scheduler_wire_task(row) for row in rows]
        enriched = _rust_call('manager.enrich_listed_tasks', {
            'rows': rows,
            'now_iso': datetime.now().isoformat(),
        })
        tasks = []
        for item in enriched:
            t = item['task']
            described = item.get('attribution')
            if described is not None:
                t = {**t, **described, 'creator_state': creator_state(int(user_id), t)}
            tasks.append(t)
        return tasks

    def get_task(self, task_id, *, user_id: int):
        row = _scheduler_client().query(
            'scheduler.task.get', {'task_id': task_id, 'user_id': int(user_id)})
        return _scheduler_wire_task(row) if row else None

    def update_task(self, task_id, *, user_id: int, **kwargs):
        current = (self.get_task(task_id, user_id=user_id)
                   if ('command' in kwargs or 'task_type' in kwargs) else None)
        updates = _rust_call('manager.prepare_update_task', {
            'task_id': str(task_id),
            'user_id': int(user_id),
            'kwargs': kwargs,
            'current': current,
            'allow_code_exec': _allow_code_exec(),
            'now_iso': datetime.now().isoformat(),
        })
        if not updates:
            return False
        return bool(
            _scheduler_client(write=True)
            .command('scheduler.task.update', updates, f'scheduler.update:{task_id}:{uuid.uuid4().hex}')
            .get('changed')
        )

    def control_task(self, task_id, *, user_id: int, action: str, via: str):
        """The owner's pause (``disable``), resume (``enable``) or stop (``delete``), audited."""
        from lib.scheduler.authority import creator_fields

        if action not in ('disable', 'enable', 'delete'):
            raise ValueError(f'unknown owner control: {action!r}')
        row = self.get_task(task_id, user_id=user_id)
        if row is None:
            return False
        plan = _rust_call('manager.prepare_control_task', {'action': action, 'row': row})
        scope = plan['scope']
        if plan['mode'] == 'delete':
            changed = self.delete_task(task_id, user_id=user_id)
        elif plan['mode'] == 'update_with_config':
            changed = self.update_task(
                task_id, user_id=user_id, enabled=plan['enabled'],
                tools_config=plan['tools_config'])
        else:
            changed = self.update_task(task_id, user_id=user_id, enabled=plan['enabled'])
        if changed:
            audit_log('scheduled_task_controlled', action=action, role='owner',
                      owner_user_id=int(user_id), task_id=task_id, row_scope=scope,
                      via=via, outcome='applied', **creator_fields(row))
        return bool(changed)

    def delete_task(self, task_id, *, user_id: int):
        changed = _scheduler_client(write=True).command(
            'scheduler.task.delete',
            {'task_id': task_id, 'user_id': int(user_id)},
            f'scheduler.delete:{task_id}:{uuid.uuid4().hex}',
        )
        logger.info('🗑️ Deleted task %s', task_id)
        return bool(changed.get('deleted'))

    def toggle_task(self, task_id, *, user_id: int, enabled=None):
        current = self.get_task(task_id, user_id=user_id)
        if current is None:
            return None
        value = not bool(current.get('enabled')) if enabled is None else bool(enabled)
        changed = self.update_task(task_id, user_id=user_id, enabled=int(value))
        return value if changed else None

    def get_execution_log(self, *, user_id: int, limit=20):
        with self._log_lock:
            visible = [
                entry for entry in self._execution_log
                if int(entry.get('user_id') or 0) == int(user_id)
            ]
            return list(visible[-limit:])

    def get_task_history(self, task_id: str, *, user_id: int, limit: int = 20) -> list[dict]:
        if self.get_task(task_id, user_id=user_id) is None:
            return []
        entries = self.get_execution_log(user_id=user_id, limit=max(1, int(limit)) * 5)
        return [entry for entry in entries if entry.get('task_id') == task_id][-max(1, int(limit)):]

    # ── Task Execution ──

    def _daily_probe_principal(
        self, task: dict, *, caller: PrincipalContext | None = None,
    ) -> PrincipalContext:
        worker = self._background_principal()
        owner = worker.require_owner(context='scheduled provider probe')
        if require_user_id(task.get('user_id'), context='provider probe row') != owner:
            raise PermissionError('provider probe row does not belong to the scheduler owner')
        if caller is not None:
            if (caller.kind != 'user' or caller.owner_user_id != owner
                    or caller.tenant_id != worker.tenant_id):
                raise PermissionError('provider probe caller does not match the scheduler owner and tenant')
        return _task_process_principal(task, system_scope='providers', process_principal=worker)

    def _execute_task(self, task, *, detect_principal: PrincipalContext | None = None,
                      detect_cancel_event=None):
        """Execute a single task. Returns (success, result_text)."""
        from lib.project_mod.command_log import command_identity, command_log_fields

        task_type = task['task_type']
        command = task['command']
        max_runtime = task.get('max_runtime', 300)
        process_principal = getattr(self, '_process_principal', None)

        logger.info('[Scheduler] Executing task id=%s type=%s %s',
                    task.get('id', '?'), task_type, command_log_fields(command))

        if task_type == 'storage_backup' and not _application_managed_storage_backups_enabled():
            logger.warning(
                '[Scheduler] Blocked application-managed database maintenance '
                'task type=%s id=%s on this deployment', task_type, task.get('id', '?'))
            return (False, 'Blocked: application-managed database backups are unavailable on this deployment.')

        if task_type in _CODE_EXEC_TASK_TYPES:
            if not _allow_code_exec():
                logger.warning('[Scheduler] Blocked %s task "%s" — SCHEDULER_ALLOW_CODE_EXEC is off',
                               task_type, task.get('name', '?'))
                return False, 'Blocked: code execution disabled on this deployment.'
            command_bytes, command_sha256 = command_identity(command)
            audit_log('scheduled_code_exec', task_id=task.get('id', '?'),
                      task_name=task.get('name', '?'), task_type=task_type,
                      command_bytes=command_bytes, command_sha256=command_sha256)
            from lib.scheduler.authority import read_grant
            grant = read_grant(task)
            cwd = grant.get('workspace') if grant is not None else None
            if cwd is not None and not os.path.isdir(cwd):
                return False, (
                    f'The creator\'s workspace {cwd} no longer exists; nothing ran. The owner or '
                    'the creator\'s lead can delete this task, or an agent holding code execution '
                    'can schedule it again from its own project.')
            try:
                if task_type == 'command':
                    from lib.compat import get_shell_args
                    argv = get_shell_args(command)
                else:
                    argv = [sys.executable, '-c', command]
                execution = run_bounded_process(
                    argv, max_runtime=max_runtime, job_id=str(task.get('id') or ''),
                    job_type=task_type,
                    principal=_task_process_principal(task, process_principal=process_principal),
                    cwd=cwd, cancel_event=getattr(self, '_stop_event', None),
                )
                ok, text = _rust_call('manager.format_code_output', {
                    'task_type': task_type,
                    'stdout': execution.stdout or '',
                    'stderr': execution.stderr or '',
                    'returncode': -1 if execution.returncode is None else int(execution.returncode),
                    'error': execution.error or None,
                })
                return bool(ok), str(text)
            except Exception as e:
                logger.error('[Scheduler] %s task failed %s: %s',
                             task_type.capitalize(), command_log_fields(command), e, exc_info=True)
                return (False, 'Command execution error (see logs)'
                        if task_type == 'command' else 'Python execution error (see logs)')

        if task_type == 'prompt':
            try:
                from lib.llm_dispatch import smart_chat
                content, _usage = smart_chat(
                    messages=[{'role': 'user', 'content': command}],
                    max_tokens=4096,
                    owner_user_id=_task_owner_user_id(task),
                    log_prefix='[Scheduler]',
                )
                return True, content
            except Exception as e:
                logger.error('[Scheduler] Prompt task failed %s: %s',
                             command_log_fields(command), e, exc_info=True)
                return False, 'Prompt execution error (see logs)'

        if task_type == 'storage_backup':
            try:
                summary = _scheduler_client().maintenance('system.backup', deadline=float(max_runtime))
                result = str(_rust_call('manager.format_storage_backup', {'summary': summary}))
                logger.info(
                    '[Scheduler] storage backup published: %s; durable_sequence=%s elapsed_ms=%s',
                    result, summary.get('durable_sequence'), summary.get('elapsed_ms'))
                return True, result
            except Exception as e:
                logger.error('[Scheduler] storage backup task failed: %s', e, exc_info=True)
                return False, f'Storage backup error: {e}'

        if task_type == 'storage_reclaim':
            try:
                result = _scheduler_client(write=True).command(
                    'system.reclaim', {}, None, priority='maintenance', deadline=float(max_runtime))
                return True, str(_rust_call('manager.format_storage_reclaim', {'result': result}))
            except Exception as e:
                logger.error('[Scheduler] storage reclaim task failed: %s', e, exc_info=True)
                return False, f'Storage reclaim error: {e}'

        if task_type == 'provider_probe_daily':
            try:
                principal = detect_principal or self._daily_probe_principal(task)
                from lib.model_routing.probe_automation import run_daily_probe
                summary = run_daily_probe(
                    principal=principal, max_runtime=max_runtime,
                    cancel_event=detect_cancel_event or getattr(self, '_stop_event', None))
                return True, str(_rust_call('manager.sorted_json_result', {'summary': summary}))
            except Exception:
                logger.exception('[Scheduler] daily provider probe failed')
                return False, 'Daily provider probe failed; recommendations not applied (see logs)'

        if task_type == 'model_intelligence_daily':
            try:
                from lib.model_catalog.auto_update import run_model_intelligence_update
                summary = run_model_intelligence_update(
                    principal=_task_process_principal(
                        task, system_scope='providers', process_principal=process_principal),
                    max_runtime=max_runtime)
                return True, str(_rust_call('manager.sorted_json_result', {'summary': summary}))
            except Exception:
                logger.exception('[Scheduler] model intelligence update failed')
                return False, 'Model intelligence update failed (see logs)'

        if task_type == 'daily_report_backfill':
            return _run_daily_report_backfill(task, process_principal=process_principal)

        if task_type == 'reserve_reclaim':
            try:
                from lib.billing.wallet_janitor import sweep_stale_reserves
                summary = sweep_stale_reserves()
                return True, str(_rust_call('manager.format_reserve_reclaim', {'result': summary}))
            except Exception as e:
                logger.error('[Scheduler] reserve_reclaim task failed: %s', e, exc_info=True)
                return False, 'Reserve reclaim error (see logs)'

        if task_type == 'optimizer':
            try:
                import lib as _lib
                if not getattr(_lib, 'OPTIMIZER_ENABLED', True):
                    logger.info('[Scheduler] Optimizer task skipped — OPTIMIZER_ENABLED=False')
                    return True, 'skipped (optimizer disabled in Settings)'
                from lib.optimizer import run_once
                summary = run_once(
                    principal=_task_process_principal(
                        task, system_scope='optimizer:maintain', process_principal=process_principal),
                    dry_run=False)
                return True, str(_rust_call('manager.format_optimizer_summary', {'summary': summary}))
            except Exception as e:
                logger.error('[Scheduler] Optimizer task failed: %s', e, exc_info=True)
                return False, 'Optimizer execution error (see logs)'

        if task_type in _SERVICE_TASK_HANDLERS:
            return _dispatch_service_task(task)

        return False, f'Unknown task type: {task_type}'

    def run_task_now(self, task_id, *, user_id: int, principal: PrincipalContext | None = None,
                     manual_detect_admission: ManualDetectAdmission | None = None,
                     detect_only=False, detect_cancel_event=None):
        """Manually trigger a task; Detect also requires exact action admission."""
        task = self.get_task(task_id, user_id=user_id)
        if not task:
            return None, 'Task not found'

        detect = task['task_type'] == 'provider_probe_daily'
        if detect_only and (not detect or task.get('system_key') != 'daily-provider-probe'):
            return None, 'Task not found'
        if detect:
            if (not isinstance(principal, PrincipalContext)
                    or not isinstance(manual_detect_admission, ManualDetectAdmission)
                    or manual_detect_admission.principal != principal):
                return None, 'Task not found'
            try:
                manual_detect_admission.verify_current()
                detect_principal = self._daily_probe_principal(task, caller=principal)
            except (PermissionError, RuntimeError, ValueError):
                return None, 'Task not found'

        logger.info('▶️ Running task "%s" (manual trigger)', task['name'])
        # One owner-triggered run is its own occurrence: a second click must
        # execute again even inside the cron slot a scheduled run used.
        task['_occurrence'] = 'manual:' + datetime.now().isoformat()
        if detect:
            if detect_cancel_event is not None and detect_cancel_event.is_set():
                return None, 'Task not found'
            kwargs = {'detect_cancel_event': detect_cancel_event} if detect_cancel_event is not None else {}
            success, result = self._execute_task(task, detect_principal=detect_principal, **kwargs)
        else:
            success, result = self._execute_task(task)

        now = datetime.now().isoformat()
        client = _scheduler_client(write=True)
        if detect_cancel_event is not None and detect_cancel_event.is_set():
            return False, 'Detect relay authority ended; no scheduler result recorded.'
        task_ref = {'id': task_id, 'user_id': int(user_id), 'name': task['name']}
        op, payload, cmd_id = _rust_call('manager.run_result_request', {
            'task': task_ref, 'success': bool(success), 'result': result, 'now_text': now,
        })
        client.command(op, payload, cmd_id)
        logger.info('%s Task "%s" → %s', '✅' if success else '❌', task['name'], result[:200])
        entry = _rust_call('manager.execution_log_entry', {
            'task': task_ref, 'success': bool(success), 'result': result, 'now_text': now,
        })
        self._append_execution_log(entry)
        return success, result

    # ── Background Scheduler ──

    def _queue_startup_task(self, task_id: str) -> None:
        maintenance_lock = getattr(self, '_maintenance_lock', None)
        if maintenance_lock is None:
            maintenance_lock = self._maintenance_lock = threading.Lock()
        with maintenance_lock:
            if not hasattr(self, '_startup_task_ids'):
                self._startup_task_ids = set()
            self._startup_task_ids.add(str(task_id))

    def _take_startup_tasks(self) -> set[str]:
        maintenance_lock = getattr(self, '_maintenance_lock', None)
        if maintenance_lock is None:
            return set()
        with maintenance_lock:
            return set(getattr(self, '_startup_task_ids', set()))

    def _complete_startup_task(self, task_id: str) -> None:
        maintenance_lock = getattr(self, '_maintenance_lock', None)
        if maintenance_lock is None:
            return
        with maintenance_lock:
            getattr(self, '_startup_task_ids', set()).discard(str(task_id))

    def _dispatch_claimed_task(self, task: dict) -> bool:
        """Run one claimed occurrence on its task's own thread, single-flight."""
        task_id = str(task['id'])
        with self._maintenance_lock:
            existing = self._run_threads.get(task_id)
            if existing is not None and existing.is_alive():
                self._pending_reruns[task_id] = dict(task)
                logger.info('[Scheduler] task %s is still running; its due occurrence runs when it finishes', task_id)
                return False

            def run_until_no_rerun() -> None:
                occurrence = dict(task)
                while True:
                    try:
                        self._run_claimed_task(occurrence)
                    except Exception as exc:
                        logger.error('[Scheduler] scheduled task %s failed outside result recording: %s',
                                     task_id, exc, exc_info=True)
                    with self._maintenance_lock:
                        occurrence = self._pending_reruns.pop(task_id, None)
                        if occurrence is None or self._stop_event.is_set():
                            if self._run_threads.get(task_id) is threading.current_thread():
                                self._run_threads.pop(task_id, None)
                            if occurrence is not None:
                                logger.info('[Scheduler] task %s rerun dropped: the scheduler is stopping', task_id)
                            return

            tname = str(_rust_call('manager.thread_name', {'task_id': task_id}))
            thread = threading.Thread(target=run_until_no_rerun, name=tname, daemon=True)
            self._run_threads[task_id] = thread
            thread.start()
            return True

    def _run_claimed_task(self, task: dict) -> None:
        kind = _rust_call('manager.run_claimed_kind', {'task_type': str(task.get('task_type') or '')})
        if kind == 'proactive':
            self._run_proactive_poll(task)
        else:
            self._run_and_record(task)

    def _check_and_run_due_tasks(self):
        """Check all enabled tasks via Rust batch evaluation and dispatch due work."""
        now = datetime.now()
        tasks = _scheduler_client().query('scheduler.task.list_all', {'limit': 0, 'enabled_only': True})
        tasks = [dict(_scheduler_wire_task(task)) for task in tasks]
        startup_task_ids = self._take_startup_tasks()
        actions = _rust_call('manager.evaluate_due_tasks', {
            'tasks': [
                {
                    'id': t.get('id'),
                    'schedule': t.get('schedule', ''),
                    'task_type': t.get('task_type', ''),
                    'run_count': t.get('run_count', 0),
                    'last_run': t.get('last_run'),
                    'last_poll_at': t.get('last_poll_at'),
                }
                for t in tasks
            ],
            'startup_task_ids': sorted(startup_task_ids),
            'now_iso': now.isoformat(),
        })
        if cron_matches is not _default_cron_matches:
            patched_actions = [a for a in actions if a['kind'] not in ('cron_due', 'cron_invalid')]
            handled = {a['index'] for a in patched_actions}
            for idx, task in enumerate(tasks):
                if idx in handled:
                    continue
                sched = str(task.get('schedule') or '')
                if sched.startswith('once:'):
                    continue
                try:
                    if cron_matches(sched, now):
                        patched_actions.append({'index': idx, 'kind': 'cron_due'})
                except Exception as exc:
                    patched_actions.append({
                        'index': idx, 'kind': 'cron_invalid', 'schedule': sched, 'error': str(exc),
                    })
            patched_actions.sort(key=lambda item: item['index'])
            actions = patched_actions
        for action in actions:
            task = tasks[action['index']]
            kind = action['kind']
            try:
                if kind == 'startup_claim':
                    claimed = self._claim_due_task(task, now)
                    self._complete_startup_task(str(task['id']))
                    if claimed:
                        task['_occurrence'] = scheduled_occurrence(
                            task["schedule"], now)
                        self._dispatch_claimed_task(task)
                elif kind == 'once_invalid':
                    logger.warning('[Scheduler] invalid once: schedule for task %s: %s — skipping',
                                   task.get('id', '?'), action.get('schedule', ''))
                elif kind == 'once_due':
                    if self._claim_due_task(task, now):
                        task['_occurrence'] = scheduled_occurrence(
                            task['schedule'], now)
                        self._dispatch_claimed_task(task)
                        self.toggle_task(task['id'], user_id=int(task['user_id']), enabled=False)
                elif kind == 'cron_invalid':
                    logger.debug('[Scheduler] invalid cron expression for task %s: %s (%s)',
                                 task.get('id', '?'), action.get('schedule', ''), action.get('error', ''))
                elif kind == 'cron_due':
                    if self._claim_due_task(task, now):
                        task['_occurrence'] = scheduled_occurrence(
                            task['schedule'], now)
                        self._dispatch_claimed_task(task)
            except Exception as error:
                from lib.storage import StorageError
                if isinstance(error, StorageError) and error.retryable:
                    logger.warning(
                        '[Scheduler] due task %s failed on a transient storage '
                        'error; continuing with the remaining due tasks: %s: %s',
                        task.get('id', '?'), type(error).__name__, error)
                else:
                    logger.error(
                        '[Scheduler] due task %s failed; continuing with the '
                        'remaining due tasks: %s', task.get('id', '?'), error, exc_info=True)

    def _run_and_record(self, task):
        """Run task and record result in DB."""
        logger.info('▶️ Running scheduled task "%s"', task['name'])
        success, result = self._execute_task(task)
        now = datetime.now().isoformat()
        task_ref = {'id': task['id'], 'user_id': task['user_id'], 'name': task.get('name', '')}
        op, payload, cmd_id = _rust_call('manager.run_result_request', {
            'task': task_ref, 'success': bool(success), 'result': str(result), 'now_text': now,
        })
        _scheduler_client(write=True).command(op, payload, cmd_id)
        logger.info('%s "%s" → %s', '✅' if success else '❌', task['name'], str(result)[:200])
        entry = _rust_call('manager.execution_log_entry', {
            'task': task_ref, 'success': bool(success), 'result': str(result), 'now_text': now,
        })
        self._append_execution_log(entry)

    def _append_execution_log(self, entry):
        with self._log_lock:
            self._execution_log.append(entry)
            if len(self._execution_log) > 100:
                self._execution_log = self._execution_log[-50:]

    def _run_proactive_poll(self, task):
        """Run the proactive agent poll→decide→execute cycle for task_type='agent'."""
        from lib.scheduler.proactive import (
            apply_reconcile_poll, evaluate_condition_predicate, execute_proactive_task,
            gather_system_status, is_task_executing, poll_decision, predicate_status,
            record_poll, should_auto_disable,
        )

        task_id = task['id']
        user_id = int(task['user_id'])
        pfx = f'[Proactive:{task_log_tag(task_id)}]'

        if should_auto_disable(task):
            self.update_task(task_id, user_id=user_id, enabled=False)
            logger.info('%s Auto-disabled (max_executions or expired)', pfx)
            return
        if is_task_executing(task):
            logger.debug('%s Skipping poll — previous execution still running (task_id=%s)',
                         pfx, task.get('last_execution_task_id', '?'))
            return

        kind = task.get('condition_kind', 'llm')
        logger.info('%s Starting poll #%d (kind=%s)', pfx, task.get('poll_count', 0) + 1, kind)
        status_snapshot = gather_system_status(task)
        pred = None
        if kind in ('code', 'hybrid'):
            pred = evaluate_condition_predicate(task)
            status_snapshot += predicate_status(pred)

        tier, predicate_matched, llm_agreed = 'llm', -1, -1
        tokens_used = 0
        if kind == 'code':
            outcome = apply_reconcile_poll(task, pred, llm_ready=None, llm_available=False)
            should_act, reason = outcome.authoritative_ready, outcome.note
            tier, predicate_matched, llm_agreed = outcome.tier, outcome.predicate_matched, outcome.llm_agreed
        else:
            should_act, reason, tokens_used = poll_decision(task, status_snapshot=status_snapshot)
            if kind == 'hybrid':
                llm_ok = not str(reason).startswith(('Parse error', 'LLM error'))
                outcome = apply_reconcile_poll(task, pred, llm_ready=should_act, llm_available=llm_ok)
                should_act = outcome.authoritative_ready
                reason = f'{reason} [{outcome.note}]'
                tier, predicate_matched, llm_agreed = outcome.tier, outcome.predicate_matched, outcome.llm_agreed

        decision = 'act' if should_act else 'skip'
        now = datetime.now().isoformat()
        current = self.get_task(task_id, user_id=user_id) or {}
        poll_fields = _rust_call('proactive.poll_update_fields', {
            'decision': decision, 'reason': reason, 'now_text': now,
            'current': {'poll_count': current.get('poll_count', 0)},
        })
        self.update_task(task_id, user_id=user_id, **poll_fields)
        logger.info('%s Poll decision: %s — reason: %s (tokens=%d, tier=%s)',
                    pfx, decision, reason[:100], tokens_used, tier)

        if not should_act:
            record_poll(task_id, 'skip', reason, 'cheap', tokens_used, status_snapshot,
                        tier=tier, predicate_matched=predicate_matched, llm_agreed=llm_agreed,
                        user_id=user_id)
            return

        exec_task_id = execute_proactive_task(task)
        if exec_task_id:
            current = self.get_task(task_id, user_id=user_id) or {}
            exec_fields = _rust_call('proactive.execution_update_fields', {
                'execution_task_id': exec_task_id, 'now_text': now,
                'current': {'execution_count': current.get('execution_count', 0)},
            })
            self.update_task(task_id, user_id=user_id, **exec_fields)
            record_poll(task_id, 'act', reason, 'cheap', tokens_used, status_snapshot,
                        execution_task_id=exec_task_id, tier=tier,
                        predicate_matched=predicate_matched, llm_agreed=llm_agreed,
                        user_id=user_id)
            logger.info('%s 🚀 Execution started: agentic_task=%s', pfx, task_log_tag(exec_task_id))
        else:
            record_poll(task_id, 'act_failed', reason, 'cheap', tokens_used, status_snapshot,
                        tier=tier, predicate_matched=predicate_matched, llm_agreed=llm_agreed,
                        user_id=user_id)
            logger.error('%s ❌ Execution failed to start', pfx)
            audit_log('proactive_exec_failed', task_id=task_id,
                      task_name=task.get('name', '?'), reason=str(reason)[:200])

    def _ensure_builtin(self, spec_key: str, **overrides) -> tuple[dict, bool]:
        spec = _rust_call('manager.builtin_task_spec', {'key': spec_key})
        spec.update(overrides)
        return self._ensure_default_task(**spec)

    def _ensure_default_optimizer_task(self):
        try:
            task, created = self._ensure_builtin('daily-optimizer')
            import lib as _lib
            if created and not getattr(_lib, 'OPTIMIZER_ENABLED', True):
                self.toggle_task(task['id'], user_id=_task_owner_user_id(task), enabled=False)
            if created:
                logger.info('[Scheduler] Auto-registered Daily Optimizer task id=%s', task.get('id'))
        except Exception as e:
            logger.debug('[Scheduler] Could not auto-register Daily Optimizer: %s', e)

    def _ensure_default_storage_backup_task(self):
        from lib.storage.generated_v2_semantics import NATIVE_ONLINE_BACKUP_SCHEDULER_SYSTEM_KEY
        try:
            task, created = self._ensure_builtin(
                'storage-backup',
                system_key=NATIVE_ONLINE_BACKUP_SCHEDULER_SYSTEM_KEY,
                max_runtime=_storage_backup_timeout_seconds(),
            )
            if created:
                logger.info('[Scheduler] Auto-registered Storage Backup task id=%s', task.get('id'))
        except Exception as e:
            logger.debug('[Scheduler] Could not auto-register Storage Backup: %s', e)

    def _ensure_default_storage_reclaim_task(self):
        from runtime_guards import load_deployment_configuration
        from lib.storage.generated_v2_semantics import NATIVE_ONLINE_GC_SCHEDULER_SYSTEM_KEY
        try:
            if load_deployment_configuration().storage_backend != 'tofudb':
                return
            task, created = self._ensure_builtin(
                'storage-reclaim', system_key=NATIVE_ONLINE_GC_SCHEDULER_SYSTEM_KEY)
            if created:
                logger.info('[Scheduler] Auto-registered Storage Reclaim task id=%s', task.get('id'))
        except Exception as e:
            logger.debug('[Scheduler] Could not auto-register Storage Reclaim: %s', e)

    def _ensure_default_provider_probe_task(self):
        from lib.model_routing.probe_automation import DAILY_PROBE_MAX_RUNTIME
        return self._ensure_builtin('daily-provider-probe', max_runtime=DAILY_PROBE_MAX_RUNTIME)[0]

    def _ensure_default_model_intelligence_task(self):
        from lib.model_catalog.auto_update import MODEL_INTELLIGENCE_UPDATE_MAX_RUNTIME
        return self._ensure_builtin('model-intelligence-update',
                                    max_runtime=MODEL_INTELLIGENCE_UPDATE_MAX_RUNTIME)[0]

    def _ensure_default_daily_report_task(self):
        try:
            task, created = self._ensure_builtin('daily-report-backfill')
            owner_user_id = _task_owner_user_id(task)
            from lib.daily_report.storage import _load_report
            yesterday = (datetime.now().date() - timedelta(days=1)).isoformat()
            if _load_report(yesterday, owner_user_id=owner_user_id) is None:
                self._queue_startup_task(str(task['id']))
            if created:
                logger.info('[Scheduler] Auto-registered Daily Report Backfill task id=%s', task.get('id'))
            return task
        except Exception as e:
            logger.debug('[Scheduler] Could not auto-register Daily Report Backfill: %s', e)
            return None

    def _ensure_default_proactive_digest_task(self):
        return self._ensure_builtin('proactive-digest')[0]

    def _ensure_default_router_portfolio_review_task(self):
        from lib.router.portfolio.review import REVIEW_TASK
        return self._ensure_default_task(**REVIEW_TASK, enabled=True)[0]

    def _ensure_default_router_health_checks(self):
        owner_user_id = self._background_principal().require_owner(context='built-in scheduler task')
        from lib.router.binding import global_router
        if global_router(owner_user_id, create=False)['availability'] != 'available':
            return None
        from lib.router.watchdog.review import ensure_health_checks
        return ensure_health_checks(owner_user_id)

    def _ensure_default_proactive_quiet_release_task(self):
        return self._ensure_builtin('proactive-quiet-release')[0]

    def _ensure_default_reserve_reclaim_task(self):
        try:
            from lib.billing.wallet_janitor import reserve_reclaim_enabled
            enabled = reserve_reclaim_enabled()
            task, created = self._ensure_builtin('billing-reserve-reclaim', enabled=enabled)
            if created:
                logger.info('[Scheduler] Auto-registered Billing Reserve Reclaim task id=%s enabled=%s',
                            task.get('id'), enabled)
        except Exception as e:
            logger.debug('[Scheduler] Could not auto-register Billing Reserve Reclaim: %s', e)

    def start(self, *, principal: PrincipalContext,
              startup_tasks: tuple[Callable[[], object], ...] = ()) -> bool:
        principal = _validated_scheduler_process_principal(principal)
        if self._thread is not None and self._thread.is_alive():
            if self._process_principal != principal:
                raise RuntimeError('running scheduler principal cannot be replaced')
            return False
        self._process_principal = principal
        self._running = True
        self._stop_event.clear()

        def _loop():
            logger.info('🕐 Background scheduler started')
            for bootstrap in startup_tasks:
                if self._stop_event.is_set():
                    return
                try:
                    bootstrap()
                except Exception as exc:
                    logger.warning('[Scheduler] built-in task bootstrap failed: %s', exc)
            tick = 0
            while self._running:
                try:
                    self._check_and_run_due_tasks()
                except Exception as e:
                    from lib.storage import StorageError
                    from lib.storage.errors import is_transient_storage_error
                    if (isinstance(e, StorageError) and e.retryable) or is_transient_storage_error(e):
                        logger.warning('[Scheduler] Transient DB error in check loop (will retry in 30s): %s: %s',
                                       type(e).__name__, e)
                    else:
                        logger.error('[Scheduler] Error in scheduler check loop: %s', e, exc_info=True)
                for label, fn in (
                    ('channel bridge reconcile', self._reconcile_channel_bridges),
                    ('GitHub channel reconcile', self._reconcile_github),
                    ('bot channel reconcile', self._reconcile_bots),
                    ('restart notice delivery', self._deliver_restart_notices),
                ):
                    try:
                        fn()
                    except Exception as e:
                        logger.warning('[Scheduler] %s failed: %s', label, e)
                tick += 1
                if tick % 4 == 0:
                    try:
                        from lib.scheduler.timer import resume_active_timers
                        resume_active_timers()
                    except Exception as e:
                        logger.debug('[Scheduler] timer watcher adopt sweep failed: %s', e)
                if self._stop_event.wait(30):
                    break

        self._thread = threading.Thread(target=_loop, daemon=True)
        self._thread.start()
        return True

    def _reconcile_channel_bridges(self):
        from lib.channels.adapters import installed_channel_adapters
        for adapter in installed_channel_adapters().values():
            adapter.supervisor.reconcile_channel_bridges(self._process_principal)

    def _reconcile_github(self):
        from lib.channels.github.supervisor import reconcile_github_sessions
        reconcile_github_sessions(self._process_principal)

    def _reconcile_bots(self):
        from lib.channels.bots.supervisor import reconcile_bot_sessions
        reconcile_bot_sessions(self._process_principal)

    def _deliver_restart_notices(self):
        from lib.server.restart_notice import deliver_restart_notices
        deliver_restart_notices()

    def stop(self, timeout: float = 2.0) -> bool:
        self._running = False
        self._stop_event.set()
        thread = self._thread
        try:
            wait_seconds = max(0.0, float(timeout))
        except (TypeError, ValueError, OverflowError) as exc:
            logger.debug('[Scheduler] invalid stop timeout; using 2.0: %s', exc)
            wait_seconds = 2.0
        deadline = time.monotonic() + wait_seconds
        if thread is not None and thread is not threading.current_thread():
            thread.join(timeout=max(0.0, deadline - time.monotonic()))
        scheduler_stopped = thread is None or not thread.is_alive()
        if scheduler_stopped and self._thread is thread:
            self._thread = None
        maintenance_lock = getattr(self, '_maintenance_lock', None)
        if maintenance_lock is None:
            run_threads = []
        else:
            with maintenance_lock:
                run_threads = list(getattr(self, '_run_threads', {}).values())
        for run_thread in run_threads:
            if run_thread is threading.current_thread():
                continue
            run_thread.join(timeout=max(0.0, deadline - time.monotonic()))
        runs_stopped = all(not item.is_alive() for item in run_threads)
        if not scheduler_stopped or not runs_stopped:
            return False
        logger.info('Stopped')
        return True


_manager = None
_manager_lock = threading.Lock()


def get_scheduler():
    """Get or create the singleton ScheduledTaskManager."""
    global _manager
    if _manager is None:
        with _manager_lock:
            if _manager is None:
                _manager = ScheduledTaskManager()
    return _manager


def start_scheduler_worker(*, principal: PrincipalContext):
    """Start the background scheduler thread and resume active timers."""
    import os as _os

    principal = _validated_scheduler_process_principal(principal)
    if _os.environ.get('TOFU_DISABLE_SCHEDULER', '').lower() in ('1', 'true', 'yes'):
        logger.info('[Scheduler] Background worker disabled (TOFU_DISABLE_SCHEDULER set)')
        return get_scheduler()

    mgr = get_scheduler()
    bootstraps = []
    if principal.owner_user_id is not None:
        bootstraps.extend([
            mgr._ensure_default_daily_report_task,
            mgr._ensure_default_provider_probe_task,
            mgr._ensure_default_model_intelligence_task,
            mgr._ensure_default_optimizer_task,
        ])
        if _application_managed_storage_backups_enabled():
            bootstraps.extend([
                mgr._ensure_default_storage_backup_task,
                mgr._ensure_default_storage_reclaim_task,
            ])
        else:
            logger.info(
                '[Scheduler] Skipping application-managed database backup '
                'tasks; the deployment platform owns PostgreSQL backup/PITR')
        bootstraps.extend([
            mgr._ensure_default_reserve_reclaim_task,
            mgr._ensure_default_proactive_digest_task,
            mgr._ensure_default_proactive_quiet_release_task,
            mgr._ensure_default_router_portfolio_review_task,
            mgr._ensure_default_router_health_checks,
        ])
    else:
        logger.info(
            '[Scheduler] Distributed scheduler has no implicit owner; personal '
            'built-in tasks and project/peer sweeps are disabled')

    mgr.start(principal=principal, startup_tasks=tuple(bootstraps))
    logger.info('[Scheduler] Background scheduler worker started')
    try:
        from lib.scheduler.timer import resume_active_timers
        resumed = resume_active_timers()
        if resumed:
            logger.info('[Scheduler] Resumed %d active timer(s)', resumed)
    except Exception as e:
        logger.warning('[Scheduler] Failed to resume timers on startup: %s', e)
    return mgr


def stop_scheduler_worker(timeout: float = 2.0) -> bool:
    with _manager_lock:
        manager = _manager
    if manager is None:
        return True
    return manager.stop(timeout=timeout)


def ensure_daily_report_schedule(*, principal: PrincipalContext) -> bool:
    if not isinstance(principal, PrincipalContext):
        raise TypeError('daily report schedule requires PrincipalContext')
    owner_user_id = principal.require_owner(context='daily report schedule')
    principal.require_scope('reports:maintain')
    with _manager_lock:
        manager = _manager
    if manager is None or not manager._running:
        logger.debug('[Scheduler] daily report compatibility start deferred: scheduler worker is not running')
        return False
    scheduler_owner = manager._background_principal().require_owner(context='daily report schedule')
    if scheduler_owner != owner_user_id:
        raise PermissionError('daily report owner does not match scheduler owner')
    return manager._ensure_default_daily_report_task() is not None


__all__ = [
    'ScheduledTaskManager',
    'get_scheduler',
    'ensure_daily_report_schedule',
    'start_scheduler_worker',
    'stop_scheduler_worker',
]
