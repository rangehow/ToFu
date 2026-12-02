"""First-attempt tool-call outcome audit events.

Single owner of the ``tool_call_outcome`` and ``ptc_program_outcome`` audit
taxonomy behind ``docs/TOOL_CALL_SUCCESS_RENDERING_DESIGN_PROPOSAL.md``
Proposal A. Each settled tool round and each terminal program run is
audited at most once; the offline report
(``debug/tool_call_success_report.py``) aggregates these lines into
first-attempt pass rates by model x tool x failure category.

These events are diagnostic evidence only — never an admission, routing,
or access gate. Emission is best-effort: a diagnostics failure must never
fail the tool round or program it describes. Argument VALUES stay out of
the payload for the same reason ``tool_gateway_repaired`` excludes them;
tool names are public catalog metadata.
"""

from __future__ import annotations

from typing import Any

from lib.log import audit_log, get_logger
from lib.tasks_pkg import _core_rust_bridge as _bridge
from lib.tool_results.tool_round_status import FAILED_TOOL_ROUND_STATUSES

logger = get_logger(__name__)

_OUTCOME_STATUSES = FAILED_TOOL_ROUND_STATUSES - {'rejected'}
_MAX_REPAIR_PATTERNS = 8


def _base(task: dict[str, Any]) -> dict[str, Any]:
    return {
        'model': str(task.get('model') or ''),
        'task_id': str(task.get('id') or ''),
        'conv_id': str(task.get('convId') or ''),
    }


def audit_round_outcome(
        task: dict[str, Any], round_entry: Any, *, status: str) -> None:
    """Emit one ``tool_call_outcome`` audit for a settled tool round."""
    try:
        if not isinstance(round_entry, dict) \
                or round_entry.get('_outcomeAudited'):
            return
        round_entry['_outcomeAudited'] = True
        status_str = str(status or '')
        from lib.tool_results.tool_rejection import tool_rejection_descriptor
        rejection = tool_rejection_descriptor(round_entry)
        typed_err = (
            _typed_error_fields(round_entry.get('results'))
            if status_str not in ('rejected', 'done')
            else {}
        )
        repaired = round_entry.get('_repaired')
        compact_round = {
            'toolName': round_entry.get('toolName'),
            'source': round_entry.get('source'),
            '_programCallId': bool(round_entry.get('_programCallId')),
            '_repaired': repaired if isinstance(repaired, dict) else None,
        }
        detail = _bridge.call('execution_and_rounds.build_round_outcome_detail', {
            'base': _base(task),
            'round_entry': compact_round,
            'status': status_str,
            'rejection': rejection if isinstance(rejection, dict) else None,
            'typed_error_fields': typed_err,
            'outcome_statuses': sorted(_OUTCOME_STATUSES),
        })
        audit_log('tool_call_outcome', **detail)
    except Exception as exc:  # diagnostics never fail the round
        logger.debug('[tool_call_outcome] round audit skipped: %s', exc)


def _typed_error_fields(results: Any) -> dict[str, Any]:
    """Extract the stable error class from a failed round's results."""
    if not isinstance(results, (list, tuple)):
        return {}
    try:
        from lib.tools.result_envelope import tool_result_error
    except Exception as exc:  # diagnostics must not depend on import order
        logger.debug('[tool_call_outcome] error envelope import skipped: %s', exc)
        return {}
    for meta in results[:4]:
        value = meta.get('content') if isinstance(meta, dict) else meta
        error = tool_result_error(value)
        if error is None:
            continue
        fields: dict[str, Any] = {'error_code': error.code, 'retryable': bool(error.retryable)}
        if error.next_action:
            fields['next_action'] = error.next_action[:120]
        return fields
    return {}


def audit_gateway_rejected_call(
        task: dict[str, Any], error: Any, *, source: str) -> None:
    """Emit ``tool_call_outcome`` for a gateway normalize-time refusal."""
    try:
        if not isinstance(error, dict):
            return
        detail = _bridge.call('execution_and_rounds.build_gateway_rejected_detail', {
            'base': _base(task),
            'error': error,
            'source': str(source or ''),
        })
        audit_log('tool_call_outcome', **detail)
    except Exception as exc:  # diagnostics never fail the gateway
        logger.debug('[tool_call_outcome] gateway audit skipped: %s', exc)


def audit_program_outcome(
        task: dict[str, Any], run: dict[str, Any], *,
        backend: str, status: str) -> None:
    """Emit one ``ptc_program_outcome`` audit for a terminal program run."""
    try:
        if not isinstance(run, dict) or run.get('_programOutcomeAudited'):
            return
        run['_programOutcomeAudited'] = True
        detail = _bridge.call('execution_and_rounds.build_program_outcome_detail', {
            'base': _base(task),
            'run': {
                'childCalls': [
                    {'status': child.get('status')}
                    for child in (run.get('childCalls') or ())
                    if isinstance(child, dict)
                ],
                'syntaxRepairs': list(run.get('syntaxRepairs') or ()),
                'tEnd': run.get('tEnd'),
                'tStart': run.get('tStart'),
                'error': run.get('error') if isinstance(run.get('error'), dict) else {},
            },
            'backend': str(backend or ''),
            'status': str(status or ''),
        })
        audit_log('ptc_program_outcome', **detail)
    except Exception as exc:  # diagnostics never fail the program
        logger.debug('[tool_call_outcome] program audit skipped: %s', exc)


__all__ = [
    'audit_gateway_rejected_call',
    'audit_program_outcome',
    'audit_round_outcome',
]
