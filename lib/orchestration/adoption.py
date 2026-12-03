"""Runtime evidence contract for explainable orchestration decisions (Rust-backed)."""

from __future__ import annotations

from typing import Any, Iterable

from lib.orchestration._rust_bridge import call as _rust_call

ORCHESTRATION_DECISION_VERSION = 'tofu.orchestration-decision/v2'
ORCHESTRATION_POLICY_V2 = 'tool-orchestration/v2'
_AGENT_SHAPES = frozenset({'independent_read_only_agents', 'independent_full_authority_agents'})
ORCHESTRATION_SHAPES = frozenset({'direct_execution', 'ptc_bounded_reduction', 'verified_loop'}) | _AGENT_SHAPES


def _sync_rows_in_place(rows: Any, updated: Any) -> None:
    if isinstance(rows, list) and isinstance(updated, list):
        for orig, new in zip(rows, updated):
            if isinstance(orig, dict) and isinstance(new, dict):
                for key in ('adoptionEvidence', 'projectionEvidence'):
                    if key in new:
                        orig[key] = new[key]


def record_orchestration_projection(decision: dict[str, Any] | None, *, lane: str, backend: str) -> None:
    if not isinstance(decision, dict):
        return
    res = _rust_call('adoption.record_projection', {'decision': decision, 'lane': str(lane), 'backend': str(backend)})
    if res['changed']:
        decision['projectionEvidence'] = res['decision']['projectionEvidence']


def record_orchestration_execution(
    task: dict[str, Any], *, lane: str, kind: str, backend: str = '', call_id: str = '',
    status: str = 'started', agent_count: int | None = None, child_call_count: int | None = None,
    round_index: int | None = None, output_position: int | None = None,
) -> None:
    rows = task.get('_toolOrchestrationDecisions') if isinstance(task, dict) else None
    updated = _rust_call('adoption.record_execution', {
        'decisions': rows, 'lane': str(lane), 'kind': str(kind), 'backend': str(backend or ''),
        'call_id': str(call_id or ''), 'status': str(status or 'started'),
        'agent_count': agent_count, 'child_call_count': child_call_count,
        'round_index': int(round_index) if round_index is not None else None,
        'output_position': output_position,
    })
    _sync_rows_in_place(rows, updated)


def reconcile_response_orchestration(task: dict[str, Any], assistant_message: Any, *, round_index: int) -> None:
    rows = task.get('_toolOrchestrationDecisions') if isinstance(task, dict) else None
    msg = {'_responses_items': assistant_message.get('_responses_items')} if isinstance(assistant_message, dict) else None
    _sync_rows_in_place(rows, _rust_call('adoption.reconcile_response', {
        'decisions': rows, 'assistant_message': msg, 'round_index': int(round_index),
    }))


def public_orchestration_decisions(task: dict[str, Any]) -> list[dict[str, Any]]:
    if not isinstance(task, dict):
        return []
    slim = {k: task[k] for k in ('_toolOrchestrationDecisions', 'programRuns', 'apiRounds') if k in task}
    return _rust_call('adoption.public_decisions', {'task': slim})


def validate_public_orchestration_decision(row: Any) -> None:
    _rust_call('adoption.validate_decision', {'row': row})


def orchestration_adoption_summary(task_records: Iterable[dict[str, Any]]) -> dict[str, Any]:
    return _rust_call('adoption.summary', {'task_records': list(task_records)})


__all__ = [
    'ORCHESTRATION_DECISION_VERSION', 'ORCHESTRATION_POLICY_V2', 'ORCHESTRATION_SHAPES',
    'orchestration_adoption_summary', 'public_orchestration_decisions',
    'reconcile_response_orchestration', 'record_orchestration_execution',
    'record_orchestration_projection', 'validate_public_orchestration_decision',
]
