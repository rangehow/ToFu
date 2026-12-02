"""Retry-budget caps, backoff schedule, and paced-sleep helpers (Rust-backed)."""

import random
import time

from lib.log import get_logger
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)

_ZERO_BYTE_STALL_THRESHOLD_MS = 60_000
_PREMATURE_RETRY_MAX_CLASSIC = 16
_PREMATURE_RETRY_MAX_ZERO_BYTE = 16
_PREMATURE_RETRY_MAX_ZERO_BYTE_STALLED = 2
_NO_ACTIONABLE_RETRY_MAX = 2
_NO_ACTIONABLE_CONSECUTIVE_RETRY_MAX = 1
_NO_ACTIONABLE_RETRY_STREAK_KEY = '_no_actionable_retry_streak'
_EMPTY_STOP_RETRY_MAX = 2
_CANNED_GREETING_RETRY_MAX = 2
_TOOL_CALLS_NO_PAYLOAD_RETRY_MAX = 2
_GATEWAY_LIMIT_RETRY_MAX = 2
_ZERO_BYTE_BACKOFF_BASE_S = 0.5
_ZERO_BYTE_BACKOFF_MAX_S = 8.0


def _no_actionable_retry_streak(task) -> int:
    try:
        return max(0, int(task.get(_NO_ACTIONABLE_RETRY_STREAK_KEY) or 0))
    except (AttributeError, TypeError, ValueError, OverflowError):
        return 0


def _record_no_actionable_retry(task) -> int:
    retry_count = _no_actionable_retry_streak(task) + 1
    task[_NO_ACTIONABLE_RETRY_STREAK_KEY] = retry_count
    return retry_count


def _clear_no_actionable_retry_streak(task) -> None:
    task.pop(_NO_ACTIONABLE_RETRY_STREAK_KEY, None)


def _zero_byte_backoff_seconds(attempt: int) -> float:
    base = float(
        _rust_bridge.call(
            'stream_handler.zero_byte_backoff_base', {'attempt': int(attempt)}, sanitize=True
        )
    )
    return base + random.uniform(0.0, 0.5)


def _interruptible_sleep(seconds: float, task) -> None:
    deadline = time.monotonic() + seconds
    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0 or task.get('aborted'):
            return
        time.sleep(min(0.1, remaining))
