"""Watchdog reviews over the existing scheduler (docs/ROUTER.md R7; Rust cutover)."""
from __future__ import annotations

from datetime import datetime
import json

from lib.channels._rust_bridge import call as _rust
from lib.identity import PrincipalContext, require_user_id
from lib.log import get_logger

from ..contract import CONTRACT, validate

logger = get_logger(__name__)

try:
    import tofu_scheduler as _native
except ImportError:
    _native = None

REVIEW_TASK_TYPE = 'router_watchdog_review'
REVIEW_SYSTEM_KEY = 'router-watchdog-review'
DEFAULT_REVIEW_SCHEDULE = CONTRACT['$defs']['watchdogReviewRequest']['properties']['schedule']['default']
_REVIEW_NAME = 'Watchdog review'
_RECHECK_NAME = 'Watchdog re-check'
_OWNER_WIDE_COUNTS = frozenset({'open_signals', 'outbox_attention', 'unhealthy_channels'})
_REVIEW_COMMAND = ('Periodic Router Watchdog review (docs/ROUTER.md R7). Informational: the handler '
                   'builds the health snapshot and wakes the Watchdog when something needs judgment.')
_EVIDENCE_KEY = 'watchdogEvidence'


def review_task_id(owner: int) -> str:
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
    request = validate(dict(request), 'watchdogReviewRequest')
    current = review_state(owner)
    schedule = _validate_cron(request.get('schedule') or current['schedule'])
    return _install_review(owner, enabled=request['enabled'], schedule=schedule, principal=principal,
                           reconcile_enabled=True)


def ensure_health_checks(owner: int, *, tenant_id: str | None = None) -> dict:
    from .binding import router_watchdog
    watchdog = router_watchdog(owner, create=False)
    if watchdog['availability'] != 'available':
        watchdog = router_watchdog(owner, create=True)
    if watchdog['availability'] == 'available' and review_state(owner)['taskId'] is None:
        _install_review(owner, enabled=True, schedule=DEFAULT_REVIEW_SCHEDULE,
                        principal=watchdog_principal(owner, tenant_id), reconcile_enabled=False)
    return watchdog


def watchdog_principal(owner: int, tenant_id: str | None = None) -> PrincipalContext:
    return PrincipalContext.user(subject_id=f'router-watchdog:user:{owner}', owner_user_id=owner,
                                 tenant_id=tenant_id, scopes={'agents:scheduler'})


def _task_evidence(task: dict) -> dict:
    config = task.get('tools_config')
    if isinstance(config, str):
        try:
            config = json.loads(config)
        except (TypeError, ValueError):
            return {}
    if not isinstance(config, dict):
        return {}
    evidence = config.get(_EVIDENCE_KEY)
    return evidence if isinstance(evidence, dict) else {}


def _is_periodic(task: dict) -> bool:
    return task.get('system_key') == REVIEW_SYSTEM_KEY


def _review_occurrence(task: dict) -> str:
    attached = str(task.get('_occurrence') or '')
    if attached:
        return attached
    from lib.scheduler.cron import scheduled_occurrence
    return scheduled_occurrence(task.get('schedule'), datetime.now())


def _current_fingerprint(owner: int) -> str:
    from .compute_patrol import ingest_compute_patrols
    from .quota import settle_quota_alerts
    from .snapshot import review_fingerprint
    ingest_compute_patrols(owner)
    settle_quota_alerts(owner)
    return review_fingerprint(owner)


def _recheck_has_new_evidence(task: dict) -> bool:
    if _is_periodic(task):
        return True
    stamp = _task_evidence(task).get('fingerprint')
    if not stamp:
        return True
    owner = require_user_id(task.get('user_id'), context='watchdog re-check')
    return stamp != _current_fingerprint(owner)


def _due_time(now: datetime, after_minutes: int) -> datetime:
    res = _rust('router.watchdog.review.due_time', {
        'now_iso': now.replace(tzinfo=None).isoformat(), 'after_minutes': int(after_minutes),
    })
    return datetime.fromisoformat(res['iso']).replace(tzinfo=now.tzinfo)


def _once_due(schedule) -> datetime | None:
    if not isinstance(schedule, str) or not schedule.startswith('once:'):
        return None
    try:
        return datetime.strptime(schedule[5:], '%Y-%m-%d %H:%M')
    except ValueError:
        return None


def _recheck_config(fingerprint: str | None, idempotency_key: str) -> dict:
    evidence = {'idempotencyKey': idempotency_key}
    if fingerprint:
        evidence['fingerprint'] = fingerprint
    return {_EVIDENCE_KEY: evidence}


def _pending_recheck(manager, owner: int, watchdog_conversation_id: str) -> dict | None:
    for task in manager.list_tasks(user_id=owner):
        if (task.get('task_type') == REVIEW_TASK_TYPE
                and task.get('target_conv_id') == watchdog_conversation_id
                and str(task.get('schedule') or '').startswith('once:')):
            return task
    return None


def _merge_recheck(manager, pending: dict, owner: int, due: datetime, arguments: dict,
                   fingerprint: str | None) -> dict:
    stamp = _task_evidence(pending)
    if stamp.get('idempotencyKey') == arguments['idempotency_key']:
        if pending.get('command') != arguments['reason']:
            raise ValueError('idempotency_key was already used for a different re-check')
        return pending
    pending_due = _once_due(pending.get('schedule'))
    if (pending.get('last_execution_status') != 'running'
            and (pending_due is None or due < pending_due)):
        manager.update_task(
            pending['id'], user_id=owner, schedule='once:' + due.strftime('%Y-%m-%d %H:%M'),
            command=arguments['reason'],
            tools_config=_recheck_config(fingerprint, arguments['idempotency_key']))
        refreshed = manager.get_task(pending['id'], user_id=owner)
        if refreshed is not None:
            return refreshed
    return pending


def _arm_recheck(manager, owner: int, watchdog_conversation_id: str, task_id: str, due: datetime,
                 arguments: dict, principal: PrincipalContext) -> tuple[dict, bool]:
    fingerprint = None
    try:
        fingerprint = _current_fingerprint(owner)
    except Exception:
        logger.warning('[Watchdog] re-check evidence not stamped for owner %s', owner, exc_info=True)
    pending = _pending_recheck(manager, owner, watchdog_conversation_id)
    if pending is not None:
        return _merge_recheck(manager, pending, owner, due, arguments, fingerprint), True
    task = manager.create_task(
        _RECHECK_NAME, 'once:' + due.strftime('%Y-%m-%d %H:%M'), arguments['reason'],
        principal=principal, task_type=REVIEW_TASK_TYPE, task_id=task_id,
        description='One-shot re-check armed by the Router Watchdog.',
        target_conv_id=watchdog_conversation_id,
        tools_config=_recheck_config(fingerprint, arguments['idempotency_key']))
    return task, False


def schedule_recheck(owner: int, watchdog_conversation_id: str, arguments: dict, *,
                     principal: PrincipalContext, now: datetime | None = None) -> dict:
    arguments = validate(dict(arguments), 'watchdogScheduleRecheck')
    task_id = str(_rust('router.watchdog.review.recheck_task_id', {
        'owner': owner, 'watchdog_conversation_id': watchdog_conversation_id,
        'idempotency_key': arguments['idempotency_key'],
    })['task_id'])
    manager = _scheduler()
    task = manager.get_task(task_id, user_id=owner)
    coalesced = False
    if task is None:
        due = _due_time(now or datetime.now(), arguments['after_minutes'])
        try:
            task, coalesced = _arm_recheck(manager, owner, watchdog_conversation_id, task_id, due,
                                           arguments, principal)
        except Exception:
            task = manager.get_task(task_id, user_id=owner)
            if task is None:
                raise
    if task.get('task_type') != REVIEW_TASK_TYPE:
        raise ValueError('idempotency_key was already used for a different re-check')
    if not coalesced and task.get('command') != arguments['reason']:
        raise ValueError('idempotency_key was already used for a different re-check')
    return {'task_id': task['id'], 'schedule': task['schedule'], 'enabled': bool(task['enabled']),
            'reason': task['command'], 'coalesced': coalesced}


def _review_notice(kind: str, task: dict, counts: dict) -> str:
    if _native is not None and isinstance(task, dict) and isinstance(counts, dict):
        return _native.watchdog_review_notice(kind, task, counts)
    return str(_rust('router.watchdog.review.review_notice', {
        'kind': kind, 'task': task, 'counts': counts,
    })['text'])


def _scheduled_review_dependencies(task):
    cached = {}

    def owner():
        if 'owner' not in cached:
            cached['owner'] = require_user_id(task.get('user_id'), context='watchdog review')
        return cached['owner']

    def watchdog_read(owner_id):
        if 'watchdog' not in cached:
            from .binding import router_watchdog
            cached['watchdog'] = router_watchdog(owner_id, create=False)
        return cached['watchdog']

    def read_page(cursor):
        from .snapshot import health_snapshot, needs_review
        page = health_snapshot(owner(), after_id=cursor)
        return {'counts': needs_review(page), 'next_cursor': page['next_cursor']}

    def wake(content, command_id):
        from lib.turn_initiation import INITIATOR_PROACTIVE
        from .signals import wake_watchdog
        return wake_watchdog(
            owner(), watchdog_read(owner()), content=content,
            command_id=command_id, initiator=INITIATOR_PROACTIVE,
            origin={'scheduledTaskId': str(task.get('id') or '')})

    from .compute_patrol import ingest_compute_patrols
    from .heartbeat import record_review
    from .quota import settle_quota_alerts
    return {
        'owner': owner, 'watchdog_read': watchdog_read,
        'ingest_patrols': ingest_compute_patrols, 'settle_quota': settle_quota_alerts,
        'read_page': read_page, 'record_review': record_review, 'wake': wake,
        'occurrence': lambda: _review_occurrence(task),
        'owner_wide_counts': _OWNER_WIDE_COUNTS,
        'review_system_key': REVIEW_SYSTEM_KEY,
        'default_schedule': DEFAULT_REVIEW_SCHEDULE,
    }


def run_scheduled_review(task: dict) -> tuple[bool, str]:
    if isinstance(task, dict):
        try:
            changed = _recheck_has_new_evidence(task)
        except Exception:
            logger.warning('[Watchdog] re-check evidence read failed; waking', exc_info=True)
            changed = True
        if not changed:
            return True, ('No change since this re-check was armed; no model turn. '
                          'The periodic review or a new fault signal will wake the Watchdog.')
    if _native is not None and isinstance(task, dict):
        return _native.run_scheduled_review_task(task, _scheduled_review_dependencies(task))
    return _python_run_scheduled_review(task)


def _python_run_scheduled_review(task: dict) -> tuple[bool, str]:
    from lib.turn_initiation import INITIATOR_PROACTIVE
    from .binding import router_watchdog
    from .compute_patrol import ingest_compute_patrols
    from .heartbeat import record_review
    from .quota import settle_quota_alerts
    from .signals import wake_watchdog
    from .snapshot import health_snapshot, needs_review
    owner = require_user_id(task.get('user_id'), context='watchdog review')
    watchdog = router_watchdog(owner, create=False)
    if watchdog['availability'] != 'available':
        return False, 'The Watchdog conversation is unavailable; open the main coordinator to restore it.'
    ingest_compute_patrols(owner)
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
        record_review(owner, str(task.get('schedule') or DEFAULT_REVIEW_SCHEDULE))
        return True, 'Nothing to review: no stalled lead, open signal, outbox item or channel fault.'
    occurrence = _review_occurrence(task)
    command_id = (
        _native.watchdog_review_command_id(int(owner), str(task.get('id') or ''), occurrence)
        if _native is not None else str(_rust('router.watchdog.review.command_id', {
            'owner': owner, 'task_id': str(task.get('id') or ''), 'occurrence': occurrence,
        })['command_id'])
    )
    disposition = wake_watchdog(owner, watchdog, content=_review_notice('review' if periodic else 're-check',
                                                                        task, counts),
                                command_id=command_id, initiator=INITIATOR_PROACTIVE,
                                origin={'scheduledTaskId': str(task.get('id') or '')})
    if _native is not None:
        accepted, result = _native.watchdog_review_outcome(disposition, counts)
    else:
        out = _rust('router.watchdog.review.outcome', {'disposition': disposition, 'counts': counts})
        accepted, result = bool(out['accepted']), str(out['result'])
    if periodic:
        record_review(owner, str(task.get('schedule') or DEFAULT_REVIEW_SCHEDULE))
    return accepted, result


__all__ = ['DEFAULT_REVIEW_SCHEDULE', 'REVIEW_SYSTEM_KEY', 'REVIEW_TASK_TYPE', 'configure_review',
           'ensure_health_checks', 'review_state', 'review_task_id', 'run_scheduled_review',
           'schedule_recheck', 'watchdog_principal']
