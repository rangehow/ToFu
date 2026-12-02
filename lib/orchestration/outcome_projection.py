"""Transport and persistence projections for canonical terminal outcomes (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.outcome_domain import TerminalOutcome


def outcome_from_run_header(run: dict | None) -> TerminalOutcome | None:
    payload = dict(run) if isinstance(run, dict) else {}
    if payload and not payload.get('terminal'):
        from lib.orchestration.run_status import is_terminal_run_status
        if is_terminal_run_status(str(payload.get('status') or '')):
            payload['terminal'] = True
    res = _rust_call('lifecycle.outcome_from_run_header', {
        'run': payload,
    })
    return TerminalOutcome(**res) if res is not None else None


def project_run_header_outcome(run: dict | None) -> dict | None:
    if run is None:
        return None
    projected = _rust_call('lifecycle.project_run_header_outcome', {'run': run})
    if isinstance(projected, dict) and 'outcome' not in projected:
        from lib.orchestration.run_status import is_terminal_run_status
        if is_terminal_run_status(str(projected.get('status') or '')):
            outcome = outcome_from_run_header(projected)
            if outcome is not None:
                projected['outcome'] = outcome.as_dict()
    return projected


def project_terminal_result(
    result: dict | None,
    outcome: TerminalOutcome,
) -> dict:
    return _rust_call('lifecycle.project_terminal_result', {
        'result': result or {},
        'outcome': outcome.as_dict(),
    })


def failure_result(exc: Exception, failure_kind: str) -> dict:
    return _rust_call('lifecycle.failure_result', {
        'detail': f'{type(exc).__name__}: {exc}',
        'failure_kind': failure_kind,
    })


def aborted_result(result: dict | None) -> dict:
    return _rust_call('lifecycle.aborted_result', {'result': result or {}})


__all__ = [
    'aborted_result', 'failure_result', 'outcome_from_run_header',
    'project_run_header_outcome', 'project_terminal_result',
]
