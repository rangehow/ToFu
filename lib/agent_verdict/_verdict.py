"""lib/agent_verdict/_verdict.py — Verdict parsing + terminal-outcome classification (Rust-backed)."""

from __future__ import annotations

import re
import sys

from lib.log import audit_log, get_logger
from lib.server_boot._tail_bridge import call as _tail_call
from lib.agent_verdict._handoff import (
    _VERDICT_RE,  # noqa: F401 — re-exported by package facade
    VU_DONE_SENTINEL,  # noqa: F401
    parse_progress,  # noqa: F401
    replan_enabled,
)

logger = get_logger(__name__)

_PLAN_DEFECT_RE = re.compile(r'\[PLAN_DEFECT:\s*([^\]]+)\]', re.IGNORECASE)
_UNRESOLVED_EMOJI_RE = re.compile(r'❌')
_UNRESOLVED_PHRASE_RE = re.compile(r'\b(?:NOT met|still failing|still NOT met|unresolved)\b', re.IGNORECASE)
_LOOSE_STOP_RE = re.compile(r'\b(VERDICT:\s*STOP|approved|looks good|all (?:met|pass)|✅)\b', re.IGNORECASE)
_LOOSE_CONTINUE_RE = re.compile(r'\b(CONTINUE|not met|still (?:failing|broken)|unresolved|❌)\b', re.IGNORECASE)
_WORKER_RATIONALIZATIONS = (
    'worker did', "worker didn't", 'worker did not', 'worker needs',
    'worker should', 'still ❌', 'remaining ❌', 'remaining items', 'more iterations',
)

INCOMPLETE_STOP_REASONS = frozenset({
    'max_iterations', 'max_replans', 'replan_exhausted', 'stuck',
    'budget_exhausted', 'no_progress', 'stalled', 'vu_blocked',
    'yielded_to_human', 'aborted_mid_vu', 'superseded',
})


def _audit(event, **kw):
    import lib.agent_verdict as _pkg
    return getattr(_pkg, 'audit_log', audit_log)(event, **kw)


def _clean_feedback(text: str, match: re.Match) -> str:
    return str(_tail_call('agent_verdict.clean_feedback', {
        'text': text or '', 'match_start': match.start(),
    }))


def classify_verdict(
    text: str,
    *,
    verifier_role: str = '',
    loose_fallback: bool = False,
    strip_feedback: bool = False,
) -> dict:
    """Parse a verifier's output into a structured verdict."""
    res = _tail_call('agent_verdict.classify_verdict', {
        'text': text or '',
        'verifier_role': verifier_role,
        'loose_fallback': bool(loose_fallback),
        'strip_feedback': bool(strip_feedback),
        'replan_enabled': replan_enabled(),
        'max_int_digits': sys.get_int_max_str_digits(),
    })
    for msg in res.get('warnings') or ():
        logger.warning('%s', msg)
    for msg in res.get('infos') or ():
        logger.info('%s', msg)
    for raw in res.get('audits') or ():
        fields = dict(raw)
        event = fields.pop('event')
        if 'remaining_decimal' in fields:
            fields['remaining'] = int(fields.pop('remaining_decimal'))
        _audit(event, **fields)
    return {k: res[k] for k in ('phase', 'plan_defect', 'feedback', 'had_tag')}


def emit_native_verdict_result(result):
    """Emit the existing audit effects from a trusted native policy result."""
    for raw in result.get('audits', ()):
        fields = dict(raw)
        event = fields.pop('event')
        if 'remaining_decimal' in fields:
            fields['remaining'] = int(fields.pop('remaining_decimal'))
        logger.warning('[Verdict] Native override: %s', fields.get('reason'))
        _audit(event, **fields)
    return {key: result[key] for key in ('phase', 'plan_defect', 'feedback', 'had_tag')}


def is_incomplete_stop(reason: str) -> bool:
    """True when a loop terminated by hitting a safety cap, not by finishing."""
    return bool(_tail_call('agent_verdict.is_incomplete_stop', {'reason': reason or ''}))
