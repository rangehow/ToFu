"""Isolated-subflow lifecycle boundary for orchestration graph runs (Rust-backed)."""

from __future__ import annotations

import time
from collections.abc import Callable, Mapping
from typing import Protocol

from lib.log import get_logger
from lib.orchestration._execution_projection import render_role_brief
from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration._subflow_contract import MAX_SUBFLOW_DEPTH
from lib.orchestration.budget import OrchestrationAgentBudget
from lib.orchestration.dataflow import OrchestrationDataflow
from lib.orchestration.graph import FlowEventDeliveryError, FlowExecutionError
from lib.orchestration.outcome_domain import outcome_from_result as _outcome_from_result
from lib.orchestration.outcome_ledger import OrchestrationOutcomeLedger
from lib.orchestration.trace import OrchestrationTraceRecorder
from lib.orchestration.transcript import OrchestrationTranscript

logger = get_logger(__name__)
_ = _outcome_from_result


class OrchestrationChildExecutorPort(Protocol):
    @property
    def agents_run(self) -> int: ...
    def run(self, *, initial_context: str = '') -> dict: ...


class OrchestrationSubflowAborted(Exception):
    """Signal translated to the graph interpreter's internal abort unwind."""


class OrchestrationSubflowRuntime:
    """Execute one isolated subflow through an explicit child factory port."""

    def __init__(
        self, *, budget: OrchestrationAgentBudget, depth: int,
        resolver: Callable[[str], dict] | None,
        child_executor_factory: Callable[[dict], OrchestrationChildExecutorPort],
        dataflow: OrchestrationDataflow, outcomes: OrchestrationOutcomeLedger,
        trace_recorder: OrchestrationTraceRecorder, transcript: OrchestrationTranscript,
        emit: Callable[[dict], None], on_child_agents: Callable[[int], None],
        scoped_child_executor_factory=None,
    ) -> None:
        self._budget, self._depth, self._resolver = budget, max(0, int(depth)), resolver
        self._child_executor_factory = child_executor_factory
        self._scoped_child_executor_factory = scoped_child_executor_factory
        self._dataflow, self._outcomes = dataflow, outcomes
        self._trace_recorder, self._transcript = trace_recorder, transcript
        self._emit, self._on_child_agents = emit, on_child_agents

    def run(self, node: dict, context: str, *, iteration: int) -> str:
        if self._budget.remaining() <= 0:
            raise FlowExecutionError(f'agent budget exhausted ({self._budget.limit})')
        plan = _rust_call('engine.subflow_prepare', {'node': node, 'depth': self._depth, 'max_depth': MAX_SUBFLOW_DEPTH})
        node_id, role, emits = plan['node_id'], plan['role'], plan['emits']
        child_definition = self._resolve_definition(node_id, plan)
        self._emit(plan['step_start_event'])
        started = time.monotonic()

        child_executor = (
            self._scoped_child_executor_factory(child_definition, node_id)
            if self._scoped_child_executor_factory is not None
            else self._child_executor_factory(child_definition)
        )
        try:
            raw_result = child_executor.run(initial_context=context)
        except FlowEventDeliveryError:
            raise
        except Exception as exc:
            logger.error('[FlowEngine] isolated subflow %s crashed: %s', node_id, exc, exc_info=True)
            raw_result = {'ok': False, 'status': 'failed', 'final': '', 'error': str(exc)}
        self._on_child_agents(child_executor.agents_run)

        fin = _rust_call('engine.subflow_finalize', {
            'node_id': node_id, 'role': role, 'emits': emits, 'context': context,
            'raw_result': dict(raw_result) if isinstance(raw_result, Mapping) else None,
            'raw_type_name': None if isinstance(raw_result, Mapping) else type(raw_result).__name__,
        })
        if fin['aborted']:
            raise OrchestrationSubflowAborted()
        output, status, error = fin['output'], fin['status'], fin['error']
        if fin['outcome_category'] == 'incomplete':
            self._outcomes.record_loop_exit(node_id=node_id, reason=fin['stop_reason'], iterations=0)
        elif fin['outcome_category'] == 'failure' and status != 'failed':
            self._outcomes.record_node_failure(node_id=node_id, role=role, error=fin['runtime_error'])

        elapsed = time.monotonic() - started
        self._transcript.record(node_id, role, output, status, error, elapsed)
        self._trace_recorder.capture(
            node, iteration=iteration, brief=render_role_brief(node),
            input_context=context, output=output, status=status, error=error,
            elapsed=elapsed, emits=emits, isolation='isolated', subflow=True,
        )
        self._dataflow.publish_outputs(node, output, [], 0)
        self._emit(fin['step_complete_event'])
        if fin['fail_message']:
            raise FlowExecutionError(fin['fail_message'])
        return fin['next_context']

    def _resolve_definition(self, node_id, plan: dict) -> dict:
        if plan['embedded_definition'] is not None:
            return plan['embedded_definition']
        reference = plan['ref_id']
        if not (self._resolver and reference):
            raise FlowExecutionError(
                f'isolated subflow {node_id!r} has ref {reference!r} but no resolver was supplied')
        child = self._resolver(reference)
        if not isinstance(child, dict):
            raise FlowExecutionError(
                f'isolated subflow {node_id!r} ref {reference!r} did not resolve to a definition')
        return child


__all__ = ['OrchestrationChildExecutorPort', 'OrchestrationSubflowAborted', 'OrchestrationSubflowRuntime']
