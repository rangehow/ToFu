"""lib/scheduler/timer/_crud.py — Owner-scoped Timer CRUD backed by Rust `tofu-scheduler-cli`."""

from __future__ import annotations

import uuid
from datetime import datetime
from typing import TYPE_CHECKING, Any

from lib.log import get_logger
from lib.scheduler._rust_bridge import call as _rust_call, json_safe_raw as _json_safe_num

from ._state import _active_timers as _active_timers, _timers_lock as _timers_lock, remove_live_watcher as remove_live_watcher

if TYPE_CHECKING:
    from ._loop import TimerContinuationOutcome

logger = get_logger(__name__)


def _timer_client(*, write: bool = False):
    from lib.storage import get_storage_client
    return get_storage_client(write=write)


def create_timer(*, user_id: int, conv_id: str, check_instruction: str, continuation_message: str,
                 poll_interval: int = 60, max_polls: int = 120, check_command: str = '',
                 tools_config: dict | None = None, source_task_id: str = '',
                 condition_command: str = '', condition_regex: str = '') -> dict[str, Any]:
    timer_id = 'tmr_' + str(uuid.uuid4())[:8]
    prepared = _rust_call('timer.prepare_create', {
        'user_id': int(user_id), 'timer_id': timer_id, 'conv_id': str(conv_id or ''),
        'check_instruction': str(check_instruction or ''), 'continuation_message': str(continuation_message or ''),
        'poll_interval': _json_safe_num(poll_interval), 'max_polls': _json_safe_num(max_polls),
        'check_command': str(check_command or ''), 'tools_config': {} if tools_config is None else tools_config,
        'source_task_id': str(source_task_id or ''), 'condition_command': str(condition_command or ''),
        'condition_regex': str(condition_regex or ''), 'now_iso': datetime.now().isoformat(),
    })
    for warning in prepared.get('warnings') or ():
        logger.warning('%s', warning)
    payload = prepared['payload']
    timer = _timer_client(write=True).command('timer.create', payload, timer_id)['timer']
    from ._notify import notify_timer_changed
    notify_timer_changed('created', user_id=user_id)
    logger.info('[Timer:%s] Created — conv=%s poll_interval=%ds max_polls=%d kind=%s',
                timer_id, conv_id, payload['poll_interval'], payload['max_polls'], payload['condition_kind'])
    return timer


def cancel_timer(timer_id: str, *, user_id: int) -> bool:
    req = _rust_call('timer.prepare_status_transition', {
        'timer_id': timer_id, 'user_id': int(user_id), 'kind': 'cancelled',
        'now_iso': datetime.now().isoformat(),
    })
    if not _timer_client(write=True).command(req['operation'], req['payload'], req['command_id']).get('changed'):
        return False
    remove_live_watcher(timer_id)
    from ._poll import _reconcile_audit, _reconcile_audit_lock
    with _reconcile_audit_lock:
        _reconcile_audit.pop(timer_id, None)
    from ._notify import notify_timer_changed
    notify_timer_changed(req['notify_change'], user_id=user_id)
    logger.info('[Timer:%s] Cancelled', timer_id)
    return True


def force_trigger_timer(timer_id: str, *, user_id: int) -> 'TimerContinuationOutcome | None':
    from ._loop import _execute_continuation
    timer = get_timer(timer_id, user_id=user_id)
    if not timer or timer['status'] != 'active':
        if timer:
            logger.warning('[Timer:%s] Cannot trigger — status=%s', timer_id, timer['status'])
        return None
    return _execute_continuation(timer)


def get_timer(timer_id: str, *, user_id: int) -> dict[str, Any] | None:
    return _get_timer_row(timer_id, user_id=user_id)


def list_active_timers(*, user_id: int) -> list[dict[str, Any]]:
    return _timer_client().query('timer.list', {'user_id': int(user_id), 'limit': 50})


def has_timer_history(*, user_id: int) -> bool:
    return bool(_timer_client().query('timer.history', {'user_id': int(user_id)}))


def get_timer_poll_log(timer_id: str, *, user_id: int, limit: int = 30) -> list[dict]:
    return _timer_client().query('timer.poll.log', {'timer_id': timer_id, 'user_id': int(user_id), 'limit': limit})


def _get_timer_row(timer_id: str, *, user_id: int) -> dict[str, Any] | None:
    return _timer_client().query('timer.get', {'timer_id': timer_id, 'user_id': int(user_id)})
