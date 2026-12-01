"""Timer tool adapters.

Argument validation, continuation config extraction, handoff receipt assembly,
and list/status/log rendering execute in Rust (``tofu-scheduler-cli``).
"""

from __future__ import annotations

import json
import time

from lib.agent_core.events import EventType, build_event
from lib.log import get_logger
from lib.scheduler._rust_bridge import call as _rust_call
from lib.scheduler.executor._common import _json_safe_raw

logger = get_logger(__name__)

_TIMER_CREATE_KEYS = (
    'check_instruction', 'continuation_message', 'condition_command',
    '_source_conv_id', 'poll_interval', 'max_polls', 'check_command',
    '_source_task_id', 'condition_regex',
)


class TimerCreationResult(str):
    """Model text plus the creation receipt for durable result settlement."""

    def __new__(cls, text: str, receipt: dict):
        result = super().__new__(cls, text)
        result.timer_receipt = receipt
        return result


def _tool_owner_id(fn_args: dict) -> int:
    """Return the authenticated task owner carried by tool dispatch."""
    try:
        owner_id = int(fn_args.get('_user_id'))
    except (TypeError, ValueError) as exc:
        raise ValueError('Timer tools require an authenticated owner') from exc
    if owner_id < 1:
        raise ValueError('Timer tools require an authenticated owner')
    return owner_id


def _json_safe_dict(mapping: dict) -> dict:
    safe: dict = {}
    for key, val in mapping.items():
        if not isinstance(key, str):
            continue
        try:
            json.dumps(val, allow_nan=False)
            safe[key] = val
        except (TypeError, ValueError):
            continue
    return safe


def _execute_timer_create(fn_args):
    """Persist one durable watcher and release the current model task."""
    from lib.scheduler.timer import create_timer, start_timer_loop

    parent_task = fn_args.get('_parent_task')
    parent_config = parent_task.get('config', {}) if parent_task else {}

    safe_args = {}
    for key in _TIMER_CREATE_KEYS:
        if key in fn_args:
            val = fn_args[key]
            safe_args[key] = _json_safe_raw(val) if key in ('poll_interval', 'max_polls') else val

    prepared = _rust_call('timer.prepare_create_tool', {
        'fn_args': safe_args,
        'parent_config': _json_safe_dict(parent_config) if isinstance(parent_config, dict) else {},
    })
    if not prepared.get('ok'):
        return str(prepared['error_text'])
    data = prepared['data']
    for warning in data.get('warnings') or ():
        logger.warning('%s', warning)

    timer = None
    try:
        owner_id = _tool_owner_id(fn_args)
        timer = create_timer(
            user_id=owner_id,
            conv_id=data['conv_id'],
            check_instruction=data['check_instruction'],
            continuation_message=data['continuation_message'],
            poll_interval=data['poll_interval'],
            max_polls=data['max_polls'],
            check_command=data['check_command'],
            tools_config=data['tools_config'],
            source_task_id=data['source_task_id'],
            condition_command=data['condition_command'],
            condition_regex=data['condition_regex'],
        )
        start_timer_loop(timer['id'], user_id=owner_id)
    except Exception as exc:
        if timer is not None:
            try:
                from lib.scheduler.timer import cancel_timer
                cancel_timer(timer['id'], user_id=owner_id)
            except Exception as cleanup_exc:
                logger.error(
                    'Timer creation rollback failed for %s: %s',
                    timer.get('id', '?'), cleanup_exc, exc_info=True)
        if isinstance(exc, (TypeError, ValueError)):
            logger.warning('Timer creation rejected: %s', exc)
            return f'Error: {exc}'
        logger.error('Timer creation failed: %s', exc, exc_info=True)
        return 'Error: Timer watcher creation or startup failed.'

    round_num = fn_args.get('_tool_round_num')
    tool_call_id = str(fn_args.get('_tool_call_id') or '')
    handoff = _rust_call('timer.build_creation_handoff', {
        'timer': timer,
        'check_instruction': data['check_instruction'],
        'condition_command': data['condition_command'],
        'round_num': round_num,
        'tool_call_id': tool_call_id,
        'now_epoch': time.time(),
    })

    if parent_task and round_num is not None:
        for tool_round in parent_task.get('toolRounds', []):
            if tool_round.get('roundNum') == round_num:
                tool_round.update(handoff['tool_round_update'])
                break
        from lib.tasks_pkg.manager import append_event
        append_event(
            parent_task,
            build_event(EventType.TIMER_POLL_CHECK, **handoff['event_kwargs']),
        )

    return TimerCreationResult(handoff['text'], handoff['receipt'])


def _execute_timer_manage(fn_args):
    """Cancel, inspect, list, or audit timer watchers."""
    from lib.scheduler.timer import (
        cancel_timer,
        get_timer,
        get_timer_poll_log,
        list_active_timers,
    )

    try:
        owner_id = _tool_owner_id(fn_args)
    except ValueError as exc:
        return f'Error: {exc}'
    action = fn_args.get('action', '')
    timer_id = fn_args.get('timer_id', '')

    if action == 'list':
        timers = list_active_timers(user_id=owner_id)
        return str(_rust_call('timer.format_list', {'timers': timers}))

    if not timer_id:
        return 'Error: timer_id is required for this action.'
    if action == 'cancel':
        changed = cancel_timer(timer_id, user_id=owner_id)
        return (
            f'Timer {timer_id} cancelled.'
            if changed
            else f'Error: Active timer {timer_id} not found.'
        )
    if action == 'status':
        timer = get_timer(timer_id, user_id=owner_id)
        if not timer:
            return f'Error: Timer {timer_id} not found.'
        return str(_rust_call('timer.format_status', {'timer_id': timer_id, 'timer': timer}))
    if action == 'log':
        entries = get_timer_poll_log(
            timer_id, user_id=owner_id, limit=fn_args.get('limit', 20)
        )
        return str(_rust_call('timer.format_log', {'timer_id': timer_id, 'entries': entries}))
    return (
        f'Error: Unknown timer_manage action: {action}. '
        'Use cancel/status/list/log.'
    )
