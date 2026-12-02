"""Consecutive tool-timeout circuit breaker (Rust-backed)."""

from __future__ import annotations

from typing import Any

from lib.agent_core.events import EventType, build_event
from lib.log import get_logger
from lib.tasks_pkg.manager import append_event
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call

logger = get_logger(__name__)


def handle_tool_timeout_circuit_breaker(
    task: dict[str, Any],
    rs: Any,
    *,
    round_num: int,
    tid: str,
    tool_timed_out: bool,
    max_consecutive_tool_timeouts: int,
    chassis_consecutive_count: int | None = None,
) -> bool:
    """Count consecutive tool timeouts; force-stop at the ceiling."""
    decision = _rust_call('orchestrator.eval_tool_timeout_breaker', {
        'tool_timed_out': bool(tool_timed_out),
        'max_consecutive_tool_timeouts': int(max_consecutive_tool_timeouts),
        'current_consecutive': int(rs.consecutive_tool_timeouts),
        'chassis_consecutive_count': (
            int(chassis_consecutive_count) if chassis_consecutive_count is not None else None
        ),
    })
    rs.consecutive_tool_timeouts = int(decision['next_count'])
    if not decision['warn']:
        return False
    logger.warning(
        '[%s] conv=%s Tool timeout at round %d (%d/%d consecutive) model=%s',
        tid, task.get('convId', ''), round_num + 1, rs.consecutive_tool_timeouts,
        max_consecutive_tool_timeouts, rs.model)
    if not decision['force_stop']:
        return False
    logger.error(
        '[%s] conv=%s ⚠️ FORCE STOP: %d consecutive tool timeouts — breaking loop to prevent runaway task. model=%s',
        tid, task.get('convId', ''), rs.consecutive_tool_timeouts, rs.model)
    from lib.error_envelope import make_envelope as _make_env
    task['error'] = _make_env(
        'tool_timeout',
        detail=str(decision['detail']),
        model=rs.model,
        context='tool-loop',
        source='orchestrator',
        raw=str(decision['raw']),
    )
    rs.exit_reason = str(decision['exit_reason'])
    append_event(task, build_event(
        EventType.ROUND_END, roundNum=round_num, reason='tool_timeout'))
    return True
