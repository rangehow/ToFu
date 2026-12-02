"""lib/agent_verdict/_stuck.py — Non-convergence detectors for the agent loops (Rust-backed)."""

from __future__ import annotations

import os

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)

STUCK_JACCARD = 0.60
DIMINISHING_WINDOW = 4
DIMINISHING_MIN_RESOLVED = 1
DIMINISHING_TARGET_OVERLAP = 0.5


def _jaccard(a: str, b: str) -> float:
    return float(_tail_call('agent_verdict.jaccard', {'a': a or '', 'b': b or ''}))


def detect_stuck(feedback_history, *, threshold: float = STUCK_JACCARD, window: int = 2) -> bool:
    """Return True when recent verifier feedback is worded similarly (advisory)."""
    return bool(_tail_call('agent_verdict.detect_stuck', {
        'feedback_history': list(feedback_history) if feedback_history else [],
        'threshold': threshold,
        'window': window,
    }, sanitize=True, strict=False))


def autopilot_progress_window() -> int:
    """Diminishing-returns window (``TOFU_AUTOPILOT_PROGRESS_WINDOW``, default 4)."""
    raw = os.environ.get('TOFU_AUTOPILOT_PROGRESS_WINDOW', '')
    res = _tail_call('agent_verdict.parse_budget_env', {
        'raw': raw, 'default': DIMINISHING_WINDOW, 'min_value': 2,
    })
    if res['invalid']:
        logger.warning('[Autopilot] TOFU_AUTOPILOT_PROGRESS_WINDOW=%r not an int — using default %d',
                       raw.strip(), DIMINISHING_WINDOW)
    return int(res['value'])


def detect_diminishing_returns(
    ledger,
    *,
    window: int = DIMINISHING_WINDOW,
    min_resolved: int = DIMINISHING_MIN_RESOLVED,
    overlap: float = DIMINISHING_TARGET_OVERLAP,
) -> bool:
    """True when the last ``window`` turns suggest diminishing returns (advisory)."""
    return bool(_tail_call('agent_verdict.detect_diminishing_returns', {
        'ledger': list(ledger) if ledger else [],
        'window': window,
        'min_resolved': min_resolved,
        'overlap': overlap,
    }, sanitize=True, strict=False))
