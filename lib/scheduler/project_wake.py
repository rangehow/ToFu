"""Project wake execution: a due ``project_wake`` row wakes its Coordinator once.

Pure notice rendering, subject extraction, command IDs, premise checks and
outcome classification run exclusively in Rust (`tofu-scheduler-cli`).
"""
from __future__ import annotations

from datetime import datetime

from lib.identity import require_user_id
from lib.log import get_logger

from ._rust_bridge import call as _rust_call
from .authority import read_grant

logger = get_logger(__name__)


def render_wake_notice(task: dict, grant: dict) -> str:
    return str(_rust_call('wake.render_notice', {'task': task, 'grant': grant}))


def wake_notice_subject(text: str) -> str | None:
    """The scheduled task's name and note of a wake notice, else None."""
    return _rust_call('wake.notice_subject', {'text': text})


def _occurrence(task: dict) -> str:
    """The scheduler occurrence this wake belongs to.

    The scheduler attaches ``_occurrence`` to every claimed task: the latest
    cron slot, a ``once:`` schedule, or a manual trigger. Legacy or direct
    calls derive the same value via the Rust ``scheduled_occurrence`` engine.
    """
    attached = str(task.get('_occurrence') or '')
    if attached:
        return attached
    from lib.scheduler.cron import scheduled_occurrence
    return scheduled_occurrence(task.get('schedule'), datetime.now())


def _retire(task: dict, owner: int, reason: str, scheduler) -> tuple[bool, str]:
    if scheduler is None:
        from lib.scheduler.manager import get_scheduler
        scheduler = get_scheduler()
    scheduler.update_task(task['id'], user_id=owner, enabled=False)
    logger.info('[ProjectWake] task %s is inert and disabled: %s', task['id'], reason)
    return True, f'Inert, nothing delivered and the task is disabled: {reason}'


def run_project_wake(task: dict, *, bindings=None, assignments=None,
                     dispatch=None, scheduler=None) -> tuple[bool, str]:
    """Scheduler handler of ``project_wake`` rows; returns (ok, result)."""
    grant = read_grant(task)
    if grant is None:
        return False, 'Invalid project wake: the row carries no readable grant; nothing delivered.'
    owner = require_user_id(task.get('user_id'), context='project wake')
    project = grant['projectPath']
    if bindings is None:
        from lib.conversations.project_coordination import ProjectCoordinationRepository
        bindings = ProjectCoordinationRepository(owner)
    binding = bindings.read(project)
    reason = _rust_call('wake.premise', {'binding': binding, 'grant': grant})
    if reason is not None:
        return _retire(task, owner, reason, scheduler)
    creator = grant['creator']
    if creator['role'] == 'worker':
        from lib.project_dispatch.repository import ProjectDispatchError, transient_dispatch_failure
        if assignments is None:
            from lib.project_dispatch.repository import ProjectDispatchRepository
            assignments = ProjectDispatchRepository(owner, project)
        try:
            row = assignments.read(creator['assignmentId'])
        except ProjectDispatchError as error:
            if transient_dispatch_failure(error):
                return False, f'The creating Worker\u2019s grant could not be read ({error}); nothing delivered.'
            return _retire(task, owner, f'the creating Worker\u2019s assignment is gone ({error}).', scheduler)
        if row['grant'].get('revoked'):
            return _retire(task, owner, 'the creating Worker\u2019s grant was revoked.', scheduler)
    from lib.turn_initiation import INITIATOR_PROACTIVE, stamp_initiator
    if dispatch is None:
        from lib.scheduler.conversation_dispatch import dispatch_scheduled_turn as dispatch
    command_id = str(_rust_call('wake.command_id', {
        'owner': int(owner),
        'task_id': str(task['id']),
        'occurrence': _occurrence(task),
    }))
    message = stamp_initiator(
        {'role': 'user', 'content': render_wake_notice(task, grant)},
        INITIATOR_PROACTIVE,
    )
    disposition = dispatch(
        grant['coordinatorId'], message, {}, user_id=owner, command_id=command_id,
        log_prefix='[ProjectWake]', inject_mode='steer').disposition
    action, result = _rust_call('wake.outcome', {
        'coordinator_id': str(grant['coordinatorId']),
        'disposition': str(disposition),
    })
    if action == 'ok':
        return True, result
    if action == 'retire':
        return _retire(task, owner, result, scheduler)
    return False, result


__all__ = ['render_wake_notice', 'run_project_wake', 'wake_notice_subject']
