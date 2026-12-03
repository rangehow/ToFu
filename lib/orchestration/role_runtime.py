"""Leaf role execution boundary for orchestration graph runs (Rust-backed)."""

from __future__ import annotations

import time
from collections.abc import Callable

from lib.log import get_logger
from lib.orchestration._execution_projection import render_role_brief
from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.budget import OrchestrationAgentBudget
from lib.orchestration.dataflow import OrchestrationDataflow
from lib.orchestration.feedback import OrchestrationFeedbackState
from lib.orchestration.graph import FlowEventDeliveryError, FlowExecutionError
from lib.orchestration.outcome_ledger import OrchestrationOutcomeLedger
from lib.orchestration.progress import OrchestrationProgressLedger
from lib.orchestration.runner_result import (
    OrchestrationAgentResult,
    OrchestrationAgentRunnerPort,
    normalize_orchestration_agent_result,
)
from lib.orchestration.trace import OrchestrationTraceRecorder
from lib.orchestration.transcript import OrchestrationTranscript, append_role_context

logger = get_logger(__name__)


class OrchestrationRoleRuntime:
    """Execute one role node through the shared orchestration state ports."""

    def __init__(
        self, *, budget: OrchestrationAgentBudget, runner: OrchestrationAgentRunnerPort,
        dataflow: OrchestrationDataflow, feedback: OrchestrationFeedbackState,
        progress: OrchestrationProgressLedger, outcomes: OrchestrationOutcomeLedger,
        trace_recorder: OrchestrationTraceRecorder, transcript: OrchestrationTranscript,
        emit: Callable[[dict], None], on_agent_claimed: Callable[[], None],
        worker_context_policy: str = 'handoff',
    ) -> None:
        self._budget, self._runner, self._dataflow = budget, runner, dataflow
        self._feedback, self._progress, self._outcomes = feedback, progress, outcomes
        self._trace_recorder, self._transcript = trace_recorder, transcript
        self._emit, self._on_agent_claimed = emit, on_agent_claimed
        self._worker_context_policy = worker_context_policy

    def run(self, node: dict, context: str, *, iteration: int) -> str:
        output = self.run_output(node, context, iteration=iteration)
        return append_role_context(context, node.get('role', 'general'), output)

    def run_output(self, node: dict, context: str, *, iteration: int) -> str:
        return self.run_result(node, context, iteration=iteration).output

    def run_result(self, node: dict, context: str, *, iteration: int) -> OrchestrationAgentResult:
        if not self._budget.claim():
            raise FlowExecutionError(f'agent budget exhausted ({self._budget.limit})')
        self._on_agent_claimed()

        plan = _rust_call('engine.role_step_start', {'node': node})
        node_id, role = plan['node_id'], plan['role']
        shared, verifier = plan['shared'], plan['verifier']
        emits, isolation = plan['emits'], plan['isolation']

        from lib.goal_runs.worker_context import is_conversation_worker
        if is_conversation_worker(node, self._worker_context_policy):
            effective_context = self._feedback.compose_shared_context(node_id, '', include_history=False)
        else:
            effective_context = context
            typed_input = self._dataflow.compose_inputs(node)
            if typed_input is not None:
                effective_context = typed_input
            if shared:
                effective_context = self._feedback.compose_shared_context(
                    node_id, effective_context if typed_input is not None else context,
                    include_history=typed_input is None,
                )
        if verifier:
            effective_context = self._progress.append_deliverables_snapshot(effective_context, in_loop=iteration > 0)

        self._emit(plan['step_start_event'])
        started = time.monotonic()
        try:
            raw_result = self._runner(node, effective_context, iteration)
        except FlowEventDeliveryError:
            raise
        except Exception as exc:
            logger.error('[FlowEngine] agent runner crashed on %s: %s', node_id, exc, exc_info=True)
            raw_result = OrchestrationAgentResult(status='failed', error=str(exc))
        result = normalize_orchestration_agent_result(raw_result)
        state_changing, exploratory, names, reported = result.tool_usage.engine_tuple()
        elapsed = time.monotonic() - started

        self._transcript.record(
            node_id, role, result.output, result.status, result.error, elapsed,
            state_changing=state_changing, exploratory=exploratory,
        )
        if result.status == 'failed':
            self._outcomes.record_node_failure(node_id=node_id, role=role, error=result.error or 'failed')
        self._trace_recorder.capture(
            node, iteration=iteration, brief=render_role_brief(node),
            input_context=effective_context, output=result.output, status=result.status,
            error=result.error, elapsed=elapsed, emits=emits, isolation=isolation,
            state_changing=state_changing, exploratory=exploratory,
            state_changing_tools=names, thinking=result.thinking,
        )
        self._dataflow.publish_outputs(node, result.output, names, exploratory)
        self._feedback.complete_role(node_id, result.output, shared=shared, verifier=verifier)
        if verifier:
            self._feedback.record_verifier_tool_rounds(state_changing + exploratory)
        else:
            self._progress.record_producer({
                'node_id': node_id, 'role': role, 'sc_count': state_changing,
                'explore_count': exploratory, 'names': names, 'reported': reported,
            })

        self._emit(_rust_call('engine.role_step_complete', {
            'node_id': node_id, 'role': role, 'emits': emits,
            'output': result.output, 'status': result.status,
            'error': result.error, 'thinking': result.thinking,
            'resolved_model': result.model_route.resolved_model,
            'model_route': result.model_route.to_projection() if result.model_route.resolved_model else None,
            'tool_log': [dict(row) for row in result.tool_log] if result.tool_log else [],
            'output_projection': result.output_projection or None,
            'state_changing': state_changing, 'exploratory': exploratory, 'names': names,
        }))
        return result


__all__ = ['OrchestrationRoleRuntime']
