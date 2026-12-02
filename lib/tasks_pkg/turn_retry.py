"""Bounded automatic regeneration after transient provider/dispatch failures.

``should_auto_retry_turn`` is a pure decision shared by normal and fatal task
finalization. Eligible error kinds use the existing Turn recovery blocker,
attempt budget and caller opt-out. Explicit manual/condition-change policy,
protocol failures and exhausted automatic budgets cannot be retried here.

The orchestrator owns execution: it admits regeneration only before tool
entry, preserves paid usage and restores the pristine invocation input.
Owner cancellation and retained partial replies keep their existing guards.
Backoff, events, recursive invocation and terminal settlement are not duplicated
in this policy module. Inner transport retries retain their own lifecycles.
"""

from __future__ import annotations

import random

from lib.log import get_logger
from lib.tasks_pkg import _core_rust_bridge as _bridge

logger = get_logger(__name__)

_AUTO_RETRY_KINDS = frozenset({
    'ratelimit', 'no_slot', 'timeout', 'network', 'endpoint_unreachable',
    'premature_close', 'abnormal_stop', 'server_offline', 'upstream_error',
    'tool_timeout', 'context_compaction',
})
_AUTO_TURN_RETRY_MAX = 3
_AUTO_TURN_BACKOFF_BASE_S = 3.0
_AUTO_TURN_BACKOFF_MAX_S = 30.0
_AUTO_TURN_BACKOFF_JITTER_S = 1.0


def auto_turn_retry_max(cfg: dict | None = None) -> int:
    """Return the effective whole-turn retry cap."""
    cfg_payload = (
        {'autoTurnRetryMax': cfg.get('autoTurnRetryMax')}
        if isinstance(cfg, dict) else None
    )
    return int(_bridge.call('execution_and_rounds.auto_turn_retry_max', {
        'cfg': cfg_payload,
    }))


def auto_turn_backoff_seconds(attempt: int) -> float:
    """Sleep (seconds) before the ``attempt``-th whole-turn re-run."""
    base = min(
        _AUTO_TURN_BACKOFF_BASE_S * (2 ** max(0, attempt - 1)),
        _AUTO_TURN_BACKOFF_MAX_S,
    )
    return base + random.uniform(0.0, _AUTO_TURN_BACKOFF_JITTER_S)


def should_auto_retry_turn(error_envelope, attempt: int,
                           cfg: dict | None = None) -> tuple[bool, float]:
    """Decide whether a settled-error turn should be auto-re-run."""
    blocker = False
    if isinstance(error_envelope, dict) and not (cfg and cfg.get('disableAutoTurnRetry')):
        from lib.turn_lifecycle import automatic_recovery_blocker
        blocker = automatic_recovery_blocker(error_envelope) is not None
    cfg_payload = (
        {
            'disableAutoTurnRetry': cfg.get('disableAutoTurnRetry'),
            'autoTurnRetryMax': cfg.get('autoTurnRetryMax'),
        }
        if isinstance(cfg, dict) else None
    )
    res = _bridge.call('execution_and_rounds.evaluate_auto_retry_turn', {
        'error_envelope': {'kind': error_envelope.get('kind')} if isinstance(error_envelope, dict) else None,
        'attempt': int(attempt),
        'cfg': cfg_payload,
        'blocker_present': blocker,
    })
    if not res.get('retry'):
        return False, 0.0
    return True, float(res['backoff_base']) + random.uniform(0.0, _AUTO_TURN_BACKOFF_JITTER_S)
