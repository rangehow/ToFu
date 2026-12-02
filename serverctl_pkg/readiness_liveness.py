"""Readiness liveness contract: when an unanswered readiness probe means down."""
from __future__ import annotations

import socket
import urllib.error

from serverctl_pkg._rust_bridge import call as _rust_call

READINESS_PROBE_DEADLINE_SECONDS, READINESS_TIMEOUT_RUN = 10.0, 3
ANSWERED, TIMEOUT, UNANSWERED = 'answered', 'timeout', 'unanswered'
UP, SLOW, DOWN = 'up', 'slow', 'down'


def probe_outcome(error: BaseException | None) -> str:
    if error is None:
        return ANSWERED
    reason = error.reason if isinstance(error, urllib.error.URLError) else error
    return TIMEOUT if isinstance(reason, (TimeoutError, socket.timeout)) else UNANSWERED


timeout_run = lambda prev, outcome: int(_rust_call('serverctl_rl_evaluate', {'previous_run': int(prev), 'outcome': str(outcome)})['run'])
readiness_verdict = lambda outcome, run: str(_rust_call('serverctl_rl_evaluate', {'previous_run': max(0, int(run) - 1), 'outcome': str(outcome)})['verdict'])
