"""lib/agent_verdict/_config.py — Autopilot loop-budget guards + env config (Rust-backed)."""

from __future__ import annotations

import os

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)

AUTOPILOT_MAX_TURNS_DEFAULT = 40
AUTOPILOT_STUCK_WINDOW = 3
AUTOPILOT_SUMMARY_RETENTION_DEFAULT = 30


def _read_budget_env(env_name: str, default: int, min_value: int = 1) -> int:
    raw = os.environ.get(env_name, '')
    res = _tail_call('agent_verdict.parse_budget_env', {
        'raw': raw, 'default': default, 'min_value': min_value,
    })
    if res['invalid']:
        logger.warning('[Autopilot] %s=%r not an int — using default %d',
                       env_name, raw.strip(), default)
    return int(res['value'])


def autopilot_summary_retention() -> int:
    """Max concluded-run records to keep in ``settings.autopilotSummaries``."""
    return _read_budget_env('TOFU_AUTOPILOT_SUMMARY_RETENTION', AUTOPILOT_SUMMARY_RETENTION_DEFAULT)


def autopilot_max_turns() -> int:
    """VU turn budget per autopilot run (0 = unlimited)."""
    return _read_budget_env('TOFU_AUTOPILOT_MAX_TURNS', AUTOPILOT_MAX_TURNS_DEFAULT)
