"""lib/agent_verdict — Shared verdict / loop-control heuristics (facade package)."""

from __future__ import annotations

from lib.log import audit_log, get_logger  # noqa: F401 — re-exported for monkeypatch parity

logger = get_logger(__name__)

from lib.agent_verdict._handoff import (  # noqa: E402,F401
    STATE_CHANGING_TOOLS,
    STATE_CHANGING_TOOLS_WITH_CODE_EXEC,
    VU_DONE_SENTINEL,
    VU_ROLE_PROMPT,
    replan_enabled,
    count_state_changing_rounds,
    _PROGRESS_RE,
    parse_progress,
    strip_machine_tokens,
)
from lib.agent_verdict._verdict import (  # noqa: E402,F401
    _VERDICT_RE,
    _PLAN_DEFECT_RE,
    _UNRESOLVED_EMOJI_RE,
    _UNRESOLVED_PHRASE_RE,
    _LOOSE_STOP_RE,
    _LOOSE_CONTINUE_RE,
    _WORKER_RATIONALIZATIONS,
    _clean_feedback,
    classify_verdict,
    emit_native_verdict_result,
    INCOMPLETE_STOP_REASONS,
    is_incomplete_stop,
)
from lib.agent_verdict._stuck import (  # noqa: E402,F401
    STUCK_JACCARD,
    _jaccard,
    detect_stuck,
    DIMINISHING_WINDOW,
    DIMINISHING_MIN_RESOLVED,
    DIMINISHING_TARGET_OVERLAP,
    autopilot_progress_window,
    detect_diminishing_returns,
)
from lib.agent_verdict._rounds import accumulate_usage  # noqa: E402,F401
from lib.agent_verdict._config import (  # noqa: E402,F401
    AUTOPILOT_MAX_TURNS_DEFAULT,
    AUTOPILOT_STUCK_WINDOW,
    AUTOPILOT_SUMMARY_RETENTION_DEFAULT,
    autopilot_summary_retention,
    autopilot_max_turns,
)

__all__ = [
    'STATE_CHANGING_TOOLS', 'STATE_CHANGING_TOOLS_WITH_CODE_EXEC',
    'VU_DONE_SENTINEL', 'VU_ROLE_PROMPT', 'replan_enabled',
    'count_state_changing_rounds', 'parse_progress', 'strip_machine_tokens',
    'classify_verdict', 'emit_native_verdict_result',
    'is_incomplete_stop', 'INCOMPLETE_STOP_REASONS',
    'STUCK_JACCARD', 'detect_stuck', 'DIMINISHING_WINDOW',
    'DIMINISHING_MIN_RESOLVED', 'DIMINISHING_TARGET_OVERLAP',
    'autopilot_progress_window', 'detect_diminishing_returns',
    'accumulate_usage', 'AUTOPILOT_MAX_TURNS_DEFAULT',
    'AUTOPILOT_STUCK_WINDOW', 'AUTOPILOT_SUMMARY_RETENTION_DEFAULT',
    'autopilot_summary_retention', 'autopilot_max_turns',
]
