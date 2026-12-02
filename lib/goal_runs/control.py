"""Human control operations for live Flow-backed GoalRuns (Rust-backed classification)."""

from __future__ import annotations

import time

from lib.billing import _rust_bridge
from lib.log import get_logger

logger = get_logger(__name__)


def _arm_error_result(error: str) -> dict:
    return {'armed': False, 'taskIds': [], 'deferred': True, 'continuationQueued': False, 'queueId': None, 'error': error, 'markerAdded': False, 'markerCleared': False, 'settingPersisted': False, 'modeEnabled': False}


def request_goal_mode_arm(conversation_id: str, *, user_id: int) -> dict:
    from lib.conversations import set_conversation_settings
    try:
        settings = set_conversation_settings(conversation_id, {'autopilotEnabled': True}, user_id=int(user_id))
    except Exception as error:
        logger.warning('[GoalMode] arm setting write failed conv=%s: %s', conversation_id, error)
        return _arm_error_result('goal_setting_unavailable')
    if settings is None:
        return _arm_error_result('conversation_not_found')
    result = arm_goal_mode(conversation_id, user_id=int(user_id))
    result.update({'settingPersisted': True, 'modeEnabled': True})
    return result


def request_goal_mode_disarm(conversation_id: str, *, user_id: int) -> dict:
    from lib.conversations import set_conversation_settings
    setting_error = None
    try:
        settings = set_conversation_settings(conversation_id, {'autopilotEnabled': False}, user_id=int(user_id))
        setting_persisted = settings is not None
        if not setting_persisted:
            setting_error = 'conversation_not_found'
    except Exception as error:
        setting_persisted, setting_error = False, 'goal_setting_unavailable'
        logger.warning('[GoalMode] disarm setting write failed conv=%s: %s', conversation_id, error)
    result = cancel_goal_mode(conversation_id, user_id=int(user_id))
    result.update({'settingPersisted': setting_persisted, 'modeEnabled': False if setting_persisted else None, 'error': setting_error})
    return result


def arm_goal_mode(conversation_id: str, *, user_id: int) -> dict:
    from lib.message_queue import clear_autopilot_marker
    from lib.tasks_pkg.manager.runtime import chat_task_runtime
    try:
        marker_cleared = bool(clear_autopilot_marker(conversation_id, user_id=int(user_id)))
    except Exception:
        marker_cleared = False
    tasks = list(chat_task_runtime.snapshot_owned(user_id=int(user_id)))
    classified = _rust_bridge.call('goal_control_arm_classify', {'conversation_id': conversation_id, 'tasks': tasks}, sanitize=True, strict=False)
    live_tasks, active_goal_ids = [tasks[i] for i in classified['live_indices']], list(classified['active_goal_ids'])
    queued = None
    if live_tasks and not active_goal_ids:
        from lib.goal_runs.continuation import continue_goal_mode
        queued = continue_goal_mode(conversation_id, live_tasks[0].get('config') or {}, user_id=int(user_id), queue_if_busy=True)
    continuation_queued, continuation_task_id = bool((queued or {}).get('queued')), str((queued or {}).get('taskId') or '')
    task_ids = list(active_goal_ids)
    if continuation_task_id and continuation_task_id not in task_ids:
        task_ids.append(continuation_task_id)
    return {
        'armed': not (bool(live_tasks) and not task_ids and not continuation_queued), 'taskIds': task_ids,
        'deferred': not bool(task_ids or continuation_queued), 'continuationQueued': continuation_queued,
        'queueId': (queued or {}).get('queueId'), 'error': str((queued or {}).get('error') or '') or None,
        'markerAdded': False, 'markerCleared': marker_cleared,
    }


def cancel_goal_mode(conversation_id: str, *, user_id: int) -> dict:
    from lib.message_queue import KIND_GOAL_CONTINUATION, clear_autopilot_marker, clear_queue_kind
    from lib.tasks_pkg.manager.runtime import chat_task_runtime
    owner_user_id = int(user_id)
    try:
        marker_cleared = bool(clear_autopilot_marker(conversation_id, user_id=owner_user_id))
    except Exception:
        marker_cleared = False
    try:
        queued_cleared = clear_queue_kind(conversation_id, KIND_GOAL_CONTINUATION, user_id=owner_user_id)
    except Exception:
        queued_cleared = 0
    cancelled_ids: list[str] = []
    legacy_config_ids: list[str] = []
    for task in chat_task_runtime.snapshot_owned(user_id=owner_user_id):
        if task.get('convId') != conversation_id:
            continue
        config = task.get('config')
        task_id = str(task.get('id') or '')
        if isinstance(config, dict) and config.get('autopilot') is True:
            if chat_task_runtime.update_fields(task_id, fields={'config': {**config, 'autopilot': False}}, only_if_status=('pending', 'running')):
                legacy_config_ids.append(task_id)
        if not (bool(task.get('_goalRunId')) or (task.get('flow_mode') and isinstance(config, dict) and config.get('autopilot') is True)) or task.get('status') not in ('pending', 'running'):
            continue
        chat_task_runtime.abort_owned(task_id, user_id=owner_user_id)
        chat_task_runtime.update_fields(task_id, fields={'aborted': True, '_abort_timestamp': time.time(), '_abort_reason': 'human_stop'}, only_if_status=('pending', 'running'))
        cancelled_ids.append(task_id)
    return {
        'disarmed': bool(cancelled_ids or legacy_config_ids or marker_cleared or queued_cleared),
        'markerCleared': marker_cleared, 'queuedContinuationsCleared': queued_cleared,
        'taskIds': cancelled_ids, 'legacyConfigTaskIds': legacy_config_ids,
    }


def get_goal_run_report(conversation_id: str, run_id: str, *, user_id: int) -> dict:
    conversation_id, run_id = str(conversation_id or '').strip(), str(run_id or '').strip()
    if not conversation_id or not run_id:
        return {'error': 'report_unavailable'}
    from lib.goal_runs.repository import SidecarGoalRunRepository
    try:
        report = SidecarGoalRunRepository(int(user_id)).report_for_run(run_id)
    except Exception:
        return {'error': 'report_unavailable'}
    return _rust_bridge.call('goal_control_format_report', {'conversation_id': conversation_id, 'report': report}, sanitize=True, strict=False)


__all__ = ['arm_goal_mode', 'cancel_goal_mode', 'get_goal_run_report', 'request_goal_mode_arm', 'request_goal_mode_disarm']
