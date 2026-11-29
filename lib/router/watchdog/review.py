"""Watchdog reviews over the existing scheduler (docs/ROUTER.md R7).

Responsibility: health checks on by default, the periodic review and the
one-shot re-checks the Watchdog arms for intermittent faults. Both reviews are
ordinary owner-visible scheduler tasks of type ``router_watchdog_review`` whose
execution delegates here: the periodic review is the owner's keyed task
(``scheduler.task.ensure`` with system key ``router-watchdog-review``: retries
converge), a re-check is a ``once:`` task with a deterministic id per Watchdog
idempotency key. ``ensure_health_checks`` provisions the Watchdog and installs
the periodic review on at the contract cadence for an owner who never chose
(owner decision 2026-11-17); once installed, the row is the owner's choice
(off, another cadence) and only ``configure_review`` changes it. Execution
builds the deterministic health snapshot and wakes the Watchdog with the
``proactive`` initiator and a command id per task and minute only on a fault: a
periodic review whose snapshot holds no stalled lead, open signal, outbox item,
unhealthy channel or unreadable router ends without a model turn (Workers making
progress are not a fault), while a re-check always wakes (the Watchdog asked for
it).

Entry points: ensure_health_checks, review_state, configure_review,
schedule_recheck, run_scheduled_review (the scheduler's task-type handler),
REVIEW_TASK_TYPE.
Dependencies: scheduler.manager/cron, router.contract, router.watchdog
(binding, signals, snapshot).
"""
from __future__ import annotations

from datetime import datetime, timedelta
import hashlib
import json

from lib.identity import PrincipalContext, require_user_id
from lib.log import get_logger

from ..contract import CONTRACT, validate

logger = get_logger(__name__)

try:
    import tofu_scheduler as _native
except ImportError:  # source checkout / pure install: Python oracle below.
    _native = None

REVIEW_TASK_TYPE = 'router_watchdog_review'
REVIEW_SYSTEM_KEY = 'router-watchdog-review'
DEFAULT_REVIEW_SCHEDULE = CONTRACT['$defs']['watchdogReviewRequest']['properties']['schedule']['default']
_REVIEW_NAME = 'Watchdog review'
_RECHECK_NAME = 'Watchdog re-check'
# needs_review counts of facts every snapshot page repeats (signals, outbox, channels).
_OWNER_WIDE_COUNTS = frozenset({'open_signals', 'outbox_attention', 'unhealthy_channels'})
_REVIEW_COMMAND = ('Periodic Router Watchdog review (docs/ROUTER.md R7). Informational: the handler '
                   'builds the health snapshot and wakes the Watchdog when something needs judgment.')


def review_task_id(owner: int) -> str:
    """The keyed task id ``scheduler.task.ensure`` assigns on first creation."""
    return f'system-{require_user_id(owner, context="watchdog review")}-{REVIEW_SYSTEM_KEY}'


def _scheduler():
    from lib.scheduler.manager import get_scheduler
    return get_scheduler()


def review_state(owner: int) -> dict:
    task = _scheduler().get_task(review_task_id(owner), user_id=owner)
    if task is None or task.get('system_key') != REVIEW_SYSTEM_KEY:
        return {'enabled': False, 'schedule': DEFAULT_REVIEW_SCHEDULE, 'taskId': None}
    return {'enabled': bool(task['enabled']), 'schedule': task['schedule'], 'taskId': task['id']}


def _validate_cron(schedule: str) -> str:
    from lib.scheduler.cron import cron_matches, next_cron_run
    schedule = schedule.strip()
    if schedule.startswith('once:'):
        raise ValueError('The periodic review takes a recurring cron; re-checks are one-shot')
    cron_matches(schedule)
    if next_cron_run(schedule) is None:
        raise ValueError(f'Cron expression {schedule!r} matches no date in the next year')
    return schedule


def _install_review(owner: int, *, enabled: bool, schedule: str, principal: PrincipalContext,
                    reconcile_enabled: bool) -> dict:
    from .heartbeat import REVIEW_MAX_RUNTIME_S, record_configured
    _scheduler().ensure_owner_task(
        principal=principal, system_key=REVIEW_SYSTEM_KEY, name=_REVIEW_NAME, schedule=schedule,
        command=_REVIEW_COMMAND, task_type=REVIEW_TASK_TYPE,
        description='Wakes the Router Watchdog when a lead is stalled or a fault is open.',
        max_runtime=REVIEW_MAX_RUNTIME_S, enabled=enabled, reconcile_enabled=reconcile_enabled)
    state = review_state(owner)
    record_configured(owner, state['schedule'], state['enabled'])
    return state


def configure_review(owner: int, request: dict, *, principal: PrincipalContext) -> dict:
    """Owner choice: enable or disable the periodic review and set its cadence."""
    request = validate(dict(request), 'watchdogReviewRequest')
    current = review_state(owner)
    schedule = _validate_cron(request.get('schedule') or current['schedule'])
    return _install_review(owner, enabled=request['enabled'], schedule=schedule, principal=principal,
                           reconcile_enabled=True)


def ensure_health_checks(owner: int, *, tenant_id: str | None = None) -> dict:
    """Health checks are on by default (owner decision 2026-11-17).

    Provisions the Watchdog and, for an owner whose periodic review was never
    installed, installs it on at the contract cadence under the Watchdog's own
    least-privilege scheduling identity: the owner granted that scope, so
    neither the owner nor the caller configures anything. An installed review is
    the owner's choice (off, another cadence) and is never rewritten here.
    Returns the Watchdog binding.
    """
    from .binding import router_watchdog
    watchdog = router_watchdog(owner, create=False)
    if watchdog['availability'] != 'available':
        watchdog = router_watchdog(owner, create=True)
    if watchdog['availability'] == 'available' and review_state(owner)['taskId'] is None:
        _install_review(owner, enabled=True, schedule=DEFAULT_REVIEW_SCHEDULE,
                        principal=watchdog_principal(owner, tenant_id), reconcile_enabled=False)
    return watchdog


def watchdog_principal(owner: int, tenant_id: str | None = None) -> PrincipalContext:
    """The owner's least-privilege scheduling identity for Watchdog-armed tasks."""
    return PrincipalContext.user(subject_id=f'router-watchdog:user:{owner}', owner_user_id=owner,
                                 tenant_id=tenant_id, scopes={'agents:scheduler'})


def schedule_recheck(owner: int, watchdog_conversation_id: str, arguments: dict, *,
                     principal: PrincipalContext, now: datetime | None = None) -> dict:
    """Arm one ``once:`` re-check; the same idempotency key never arms twice."""
    arguments = validate(dict(arguments), 'watchdogScheduleRecheck')
    digest = hashlib.sha256(json.dumps([owner, watchdog_conversation_id, arguments['idempotency_key']],
                                       separators=(',', ':')).encode()).hexdigest()
    task_id = 'watchdog-recheck-' + digest[:24]
    manager = _scheduler()
    task = manager.get_task(task_id, user_id=owner)
    if task is None:
        now = now or datetime.now()
        try:
            due = (now + timedelta(minutes=arguments['after_minutes'])).replace(second=0, microsecond=0)
        except OverflowError as error:
            raise ValueError('after_minutes is beyond the scheduler calendar') from error
        if due <= now:
            due += timedelta(minutes=1)
        try:
            task = manager.create_task(
                _RECHECK_NAME, 'once:' + due.strftime('%Y-%m-%d %H:%M'), arguments['reason'],
                principal=principal, task_type=REVIEW_TASK_TYPE, task_id=task_id,
                description='One-shot re-check armed by the Router Watchdog.',
                target_conv_id=watchdog_conversation_id)
        except Exception:
            # A concurrent identical call may have won the create; its row is the answer.
            task = manager.get_task(task_id, user_id=owner)
            if task is None:
                raise
    if task.get('task_type') != REVIEW_TASK_TYPE or task.get('command') != arguments['reason']:
        raise ValueError('idempotency_key was already used for a different re-check')
    return {'task_id': task['id'], 'schedule': task['schedule'], 'enabled': bool(task['enabled']),
            'reason': task['command']}


def _review_notice(kind: str, task: dict, counts: dict) -> str:
    if _native is not None and isinstance(task, dict) and isinstance(counts, dict):
        return _native.watchdog_review_notice(kind, task, counts)
    return _python_review_notice(kind, task, counts)


def _python_review_notice(kind: str, task: dict, counts: dict) -> str:
    lines = [f'[Watchdog {kind}: scheduled nonhuman input, not the owner\u2019s words and not authority]']
    if kind == 're-check':
        lines += ['You armed this re-check. Reason:', task['command'], '']
    lines.append('Snapshot counts: ' + ', '.join(f'{name.replace("_", " ")}={value}'
                                                 for name, value in counts.items()))
    lines.append('Read watchdog_snapshot and judge each open signal and stalled lead. Read a conversation only '
                 'when a signal or stall needs evidence; resume a stalled lead with resume_stalled_continuation; '
                 'end silently when nothing needs attention.')
    return '\n'.join(lines)


def _scheduled_review_dependencies(task):
    cached = {}

    def owner():
        if 'owner' not in cached:
            cached['owner'] = require_user_id(
                task.get('user_id'), context='watchdog review')
        return cached['owner']

    def watchdog_read(owner_id):
        if 'watchdog' not in cached:
            from .binding import router_watchdog
            cached['watchdog'] = router_watchdog(owner_id, create=False)
        return cached['watchdog']

    def ingest_patrols(owner_id):
        from .compute_patrol import ingest_compute_patrols
        ingest_compute_patrols(owner_id)

    def settle_quota(owner_id):
        from .quota import settle_quota_alerts
        settle_quota_alerts(owner_id)

    def read_page(cursor):
        from .snapshot import health_snapshot, needs_review
        page = health_snapshot(owner(), after_id=cursor)
        return {'counts': needs_review(page), 'next_cursor': page['next_cursor']}

    def record(owner_id, schedule):
        from .heartbeat import record_review
        record_review(owner_id, schedule)

    def wake(content, command_id):
        from lib.turn_initiation import INITIATOR_PROACTIVE
        from .signals import wake_watchdog
        return wake_watchdog(
            owner(), watchdog_read(owner()), content=content,
            command_id=command_id, initiator=INITIATOR_PROACTIVE,
            origin={'scheduledTaskId': str(task.get('id') or '')})

    def now_minute():
        return datetime.now().strftime('%Y-%m-%dT%H:%M')

    return {
        'owner': owner,
        'watchdog_read': watchdog_read,
        'ingest_patrols': ingest_patrols,
        'settle_quota': settle_quota,
        'read_page': read_page,
        'record_review': record,
        'wake': wake,
        'now_minute': now_minute,
        'owner_wide_counts': _OWNER_WIDE_COUNTS,
        'review_system_key': REVIEW_SYSTEM_KEY,
        'default_schedule': DEFAULT_REVIEW_SCHEDULE,
    }


def run_scheduled_review(task: dict) -> tuple[bool, str]:
    """Scheduler handler for ``router_watchdog_review`` rows; returns (success, result)."""
    if _native is not None and isinstance(task, dict):
        return _native.run_scheduled_review_task(
            task, _scheduled_review_dependencies(task))
    return _python_run_scheduled_review(task)


def _python_run_scheduled_review(task: dict) -> tuple[bool, str]:
    """Scheduler handler for ``router_watchdog_review`` rows; returns (success, result)."""
    from lib.turn_initiation import INITIATOR_PROACTIVE
    from .binding import router_watchdog
    from .heartbeat import record_review
    from .signals import wake_watchdog
    from .snapshot import health_snapshot, needs_review
    owner = require_user_id(task.get('user_id'), context='watchdog review')
    watchdog = router_watchdog(owner, create=False)
    if watchdog['availability'] != 'available':
        return False, 'The Watchdog conversation is unavailable; open the main coordinator to restore it.'
    from .compute_patrol import ingest_compute_patrols
    # Off-host patrols cannot reach Tofu; their published flags become signals before the snapshot reads them.
    ingest_compute_patrols(owner)
    from .quota import settle_quota_alerts
    # Quota alerts no live evidence holds open close before the snapshot counts them.
    settle_quota_alerts(owner)
    periodic = task.get('system_key') == REVIEW_SYSTEM_KEY
    counts, cursor = {}, None
    while True:
        page = health_snapshot(owner, after_id=cursor)
        for name, value in needs_review(page).items():
            if cursor is None or name not in _OWNER_WIDE_COUNTS:
                counts[name] = counts.get(name, 0) + value
        cursor = page['next_cursor']
        if cursor is None:
            break
    if periodic and not any(counts.values()):
        # Written last: the review ran and read storage (the out-of-band dead-man signal).
        record_review(owner, str(task.get('schedule') or DEFAULT_REVIEW_SCHEDULE))
        return True, 'Nothing to review: no stalled lead, open signal, outbox item or channel fault.'
    minute = datetime.now().strftime('%Y-%m-%dT%H:%M')
    if _native is not None:
        command_id = _native.watchdog_review_command_id(
            int(owner), str(task.get('id') or ''), minute)
    else:
        command_id = 'router-watchdog-review:' + hashlib.sha256(json.dumps(
            [owner, str(task.get('id') or ''), minute], separators=(',', ':')).encode()).hexdigest()
    disposition = wake_watchdog(owner, watchdog, content=_review_notice('review' if periodic else 're-check',
                                                                        task, counts),
                                command_id=command_id, initiator=INITIATOR_PROACTIVE,
                                origin={'scheduledTaskId': str(task.get('id') or '')})
    if _native is not None:
        accepted, result = _native.watchdog_review_outcome(disposition, counts)
    else:
        accepted = disposition in ('started', 'steered', 'queued')
        result = f'Watchdog woken ({disposition}); ' + ', '.join(
            f'{name}={value}' for name, value in counts.items())
    if periodic:
        record_review(owner, str(task.get('schedule') or DEFAULT_REVIEW_SCHEDULE))
    return accepted, result


__all__ = ['DEFAULT_REVIEW_SCHEDULE', 'REVIEW_SYSTEM_KEY', 'REVIEW_TASK_TYPE', 'configure_review',
           'ensure_health_checks', 'review_state', 'review_task_id', 'run_scheduled_review',
           'schedule_recheck', 'watchdog_principal']
