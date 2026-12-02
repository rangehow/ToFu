"""Derive bounded research decisions and audit gates from current run receipts (Rust-backed)."""
from __future__ import annotations

from lib.research import _rust_bridge as _rb
from .observation_audit import CHECKS as AUDIT_CHECKS


def normalize_portfolio(value):
    return _rb.call('research_normalize_portfolio', {'value': value}, sanitize=True)


def authoritative(run):
    return bool(_rb.call('research_authoritative', {'run': run}, sanitize=True))


def receipt_outcome_consistent(run, protocol=None):
    """Bind explicit completed receipt outcomes to the retained run conclusion."""
    return bool(_rb.call(
        'research_receipt_outcome_consistent',
        {'run': run, 'protocol': protocol},
        sanitize=True,
    ))


def effective_outcome(run, protocol=None):
    return _rb.call(
        'research_effective_outcome',
        {'run': run, 'protocol': protocol},
        sanitize=True,
    )


def has_conflicting_evidence(runs, history=None, protocol=None):
    """Current completed receipts cannot cherry-pick opposite decisive outcomes."""
    return bool(_rb.call(
        'research_has_conflicting_evidence',
        {'runs': list(runs), 'history': history, 'protocol': protocol},
        sanitize=True,
    ))


def has_unresolved_evidence(runs, history=None, protocol=None):
    """Incomplete or contradictory conclusions cannot disappear from review."""
    return bool(_rb.call(
        'research_has_unresolved_evidence',
        {'runs': list(runs), 'history': history, 'protocol': protocol},
        sanitize=True,
    ))


def research_decision(protocol, runs, history=None):
    return _rb.call(
        'research_decision',
        {'protocol': protocol, 'runs': list(runs), 'history': history},
        sanitize=True,
    )


def manuscript_audit(runs, claims, history=None, protocol=None):
    return _rb.call(
        'research_manuscript_audit',
        {'runs': list(runs), 'claims': list(claims), 'history': history, 'protocol': protocol},
        sanitize=True,
    )


__all__ = [
    'AUDIT_CHECKS', 'authoritative', 'effective_outcome',
    'has_conflicting_evidence', 'has_unresolved_evidence',
    'manuscript_audit', 'normalize_portfolio',
    'receipt_outcome_consistent', 'research_decision',
]
