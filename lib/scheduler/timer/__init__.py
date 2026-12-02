"""lib/scheduler/timer/ — Timer Watcher facade."""
from __future__ import annotations

from lib.log import get_logger
from lib.scheduler.contract import timer_live_capacity

from ._crud import (  # noqa: F401
    _get_timer_row, cancel_timer, create_timer, force_trigger_timer,
    get_timer, get_timer_poll_log, has_timer_history, list_active_timers,
)
from ._loop import (  # noqa: F401
    _execute_continuation, check_timer_now, get_active_timer_count,
    record_requeued_continuation, resume_active_timers, start_timer_loop,
)
from ._poll import (  # noqa: F401
    _POLL_SYSTEM_PROMPT, _apply_reconcile_poll, _build_poll_tools,
    _count_trailing_ambiguous_code_polls, _execute_poll_tool, _increment_poll_count,
    _mark_exhausted, _mark_expired, _reconcile_audit, _reconcile_audit_lock,
    _record_poll, _run_check_command, poll_timer,
)
from ._runtime import shutdown_timer_watchers  # noqa: F401
from ._state import _active_timers, _timers_lock  # noqa: F401

logger = get_logger(__name__)

__all__ = [
    'create_timer', 'cancel_timer', 'force_trigger_timer', 'check_timer_now',
    'record_requeued_continuation', 'get_timer', 'list_active_timers', 'has_timer_history',
    'get_timer_poll_log', 'poll_timer', 'start_timer_loop', 'resume_active_timers',
    'get_active_timer_count', 'shutdown_timer_watchers', 'timer_live_capacity',
    '_record_poll', '_increment_poll_count', '_mark_exhausted',
]
