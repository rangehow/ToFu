"""Owned task snapshots and bounded completion waits for the unified poll tool.

Snapshot and running-list formatting execute in Rust (``tofu-scheduler-cli``).
Live task lookups and wait sleeps remain here.
"""

import time as _time

from lib.log import get_logger
from lib.scheduler._rust_bridge import call as _rust_call
from lib.scheduler.executor._common import _coerce_int_arg
from lib.task_replay.task_replay import TASK_REPLAY_TERMINAL_STATUSES

logger = get_logger(__name__)


def _task_snapshot(task: dict) -> str:
    """Render complete terminal evidence consistently for every poll path."""
    payload_task = {
        key: task.get(key)
        for key in ('id', 'convId', 'status', 'content', 'created_at', 'error')
        if key in task
    }
    return str(_rust_call('executor.format_await_snapshot', {
        'task': payload_task,
        'now_epoch': _time.time(),
        'terminal_statuses': list(TASK_REPLAY_TERMINAL_STATUSES),
    }))


def _aborted_wait(parent_task: dict) -> str:
    """A person's Stop keeps its words; a restart's cut is a pause, never a Stop."""
    from lib.turn_verdict import PAUSE_ABORT_REASONS, aborted_wait_text
    reason = parent_task.get('_abort_reason')
    if str(reason or '') in PAUSE_ABORT_REASONS:
        return aborted_wait_text(reason)
    return 'Wait cancelled: your task was aborted by the user.'


def _execute_await_task(fn_args, *, user_id: int, max_wait_s: float = 60,
                        interrupted=None):
    """List owned running tasks, inspect status, or wait at most ``max_wait_s``."""
    from lib.tools.poll import POLL_WAIT_CAP_S
    from lib.tasks_pkg.manager.runtime import chat_task_runtime

    action = fn_args.get('action', 'list')

    if action == 'list':
        running = [
            {
                'task_id': task['id'],
                'conv_id': task.get('convId', '?'),
                'elapsed': round(_time.time() - task.get('created_at', _time.time())),
                'content_len': len(task.get('content') or ''),
            }
            for task in chat_task_runtime.snapshot_owned(user_id=int(user_id))
            if task.get('status') == 'running'
        ]
        return str(_rust_call('executor.format_await_running_list', {'running': running}))

    task_id = fn_args.get('task_id', '')
    if not task_id:
        return 'Error: a task handle is required. Use poll() for a snapshot of accessible handles.'

    def read_owned():
        return chat_task_runtime.get_owned(task_id, user_id=int(user_id))

    unavailable = f'Task {task_id} is unavailable; no terminal outcome is verified.'
    if action == 'status':
        task = read_owned()
        return _task_snapshot(task) if task else unavailable

    if action == 'wait':
        timeout = max(0, min(_coerce_int_arg('timeout', fn_args.get('timeout', 60), 60),
                             int(max_wait_s)))
        poll_interval = max(_coerce_int_arg('poll_interval', fn_args.get('poll_interval', 5), 5), 2)
        deadline = _time.monotonic() + timeout
        parent_task = fn_args.get('_parent_task')

        task = read_owned()
        if not task:
            return unavailable
        if task.get('status') in TASK_REPLAY_TERMINAL_STATUSES:
            return _task_snapshot(task)

        logger.info('[AwaitTask] Waiting for task %s (timeout=%ds, poll=%ds)',
                    task_id, timeout, poll_interval)
        while _time.monotonic() < deadline:
            if parent_task and parent_task.get('aborted'):
                return _aborted_wait(parent_task)
            _time.sleep(min(poll_interval, max(0, deadline - _time.monotonic())))
            if parent_task and parent_task.get('aborted'):
                return _aborted_wait(parent_task)
            task = read_owned()
            if not task:
                return unavailable
            if task.get('status') in TASK_REPLAY_TERMINAL_STATUSES:
                return _task_snapshot(task)
            if interrupted is not None and interrupted() == 'pending_input':
                return ('Wait ended early: new input is waiting for this turn '
                        'and is delivered right after this tool call; no '
                        f'terminal outcome is verified.\n{_task_snapshot(task)}')

        task = read_owned()
        if not task:
            return unavailable
        if task.get('status') in TASK_REPLAY_TERMINAL_STATUSES:
            return _task_snapshot(task)
        return (
            f'Wait bound reached after {timeout}s; no terminal outcome is verified.\n'
            f'{_task_snapshot(task)}\n'
            f'Use poll(id={task_id!r}, wait_s={POLL_WAIT_CAP_S}) only when no '
            'useful work remains.'
        )

    return f'Error: Unknown task polling action: {action}. Use list/wait/status.'
