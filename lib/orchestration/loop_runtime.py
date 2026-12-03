"""Verifier-loop coordination boundary for orchestration graph runs (Rust-backed)."""

from __future__ import annotations

from collections.abc import Callable, Mapping

from lib.agent_verdict import strip_machine_tokens as _strip_machine_tokens
from lib.log import get_logger
from lib.orchestration._role_axes import VERIFIER_ROLES
from lib.orchestration._runtime_params import resolve_node_runtime_param
from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.feedback import OrchestrationFeedbackState
from lib.orchestration.graph import GraphNavigator
from lib.orchestration.loop_policy import (
    BUDGET_POLICY_BOUNDED,
    BUDGET_POLICY_CHECKPOINT_EXTEND,
    LOOP_BUDGET_POLICIES,
    MAX_REPLANS,
    MAX_ZERO_DELIVERABLE_TURNS,
    advance_zero_deliverable_streak,
    should_inject_zero_deliverable,
)
from lib.orchestration.outcome_ledger import OrchestrationOutcomeLedger
from lib.orchestration.progress import OrchestrationProgressLedger
from lib.orchestration.transcript import OrchestrationTranscript

logger = get_logger(__name__)

_LOOP_CONSTS = _rust_call('loop.constants', {})
ZERO_DELIVERABLE_DIRECTIVE: str = _LOOP_CONSTS['ZERO_DELIVERABLE_DIRECTIVE']
REPEATED_FEEDBACK_DIRECTIVE: str = _LOOP_CONSTS['REPEATED_FEEDBACK_DIRECTIVE']
DIMINISHING_RETURNS_DIRECTIVE: str = _LOOP_CONSTS['DIMINISHING_RETURNS_DIRECTIVE']
GOAL_COMPLETION_EVIDENCE_DIRECTIVE: str = _LOOP_CONSTS['GOAL_COMPLETION_EVIDENCE_DIRECTIVE']
GOAL_REMAINING_DIRECTIVE: str = _LOOP_CONSTS['GOAL_REMAINING_DIRECTIVE']
GOAL_STOP_VERIFY_CHALLENGE_DIRECTIVE: str = _LOOP_CONSTS['GOAL_STOP_VERIFY_CHALLENGE_DIRECTIVE']
GOAL_STOP_VACUOUS_CHALLENGE_DIRECTIVE: str = _LOOP_CONSTS['GOAL_STOP_VACUOUS_CHALLENGE_DIRECTIVE']
GOAL_BUDGET_CHECKPOINT_DIRECTIVE: str = _LOOP_CONSTS['GOAL_BUDGET_CHECKPOINT_DIRECTIVE']
GOAL_BLOCKED_REMAINING_DIRECTIVE: str = _LOOP_CONSTS['GOAL_BLOCKED_REMAINING_DIRECTIVE']
GOAL_BLOCKED_JUSTIFICATION_DIRECTIVE: str = _LOOP_CONSTS['GOAL_BLOCKED_JUSTIFICATION_DIRECTIVE']
GOAL_BLOCKED_CHALLENGE_DIRECTIVE: str = _LOOP_CONSTS['GOAL_BLOCKED_CHALLENGE_DIRECTIVE']
GOAL_BLOCKED_MIN_JUSTIFICATION_CHARS: int = _LOOP_CONSTS['GOAL_BLOCKED_MIN_JUSTIFICATION_CHARS']


class OrchestrationLoopAborted(Exception):
    """Signal translated to the graph interpreter's internal abort unwind."""


class OrchestrationLoopRuntime:
    """Coordinate one bounded producer/verifier loop via Rust state machine."""

    def __init__(
        self, *, navigator: GraphNavigator, nodes: Mapping[str, dict],
        max_iterations: int, feedback: OrchestrationFeedbackState,
        progress: OrchestrationProgressLedger, outcomes: OrchestrationOutcomeLedger,
        transcript: OrchestrationTranscript, emit: Callable[[dict], None],
        abort_check: Callable[[], bool], walk: Callable[..., str],
        run_replan: Callable[[str, str, str | None, int], str],
        classify_verdict: Callable[..., tuple], progress_parser: Callable[[str], tuple],
        on_iteration_change: Callable[[int], None],
        budget_policy: str = BUDGET_POLICY_BOUNDED,
    ) -> None:
        self._navigator, self._nodes = navigator, nodes
        self._max_iterations = max(1, int(max_iterations))
        self._feedback, self._progress = feedback, progress
        self._outcomes, self._transcript = outcomes, transcript
        self._emit, self._abort_check, self._walk = emit, abort_check, walk
        self._run_replan, self._classify_verdict = run_replan, classify_verdict
        self._progress_parser, self._on_iteration_change = progress_parser, on_iteration_change
        if budget_policy not in LOOP_BUDGET_POLICIES:
            raise ValueError(f'unsupported loop budget policy: {budget_policy!r}')
        self._budget_policy = budget_policy

    def run(self, loop_id: str, context: str) -> tuple[str, str | None]:
        native = getattr(self._navigator, 'supports_native_loop', None)
        if callable(native) and native():
            return self._run_native(loop_id, context)
        return self._run_python(loop_id, context)

    def _run_native(self, loop_id, context):
        from lib.agent_verdict import autopilot_progress_window, replan_enabled, emit_native_verdict_result
        import sys
        config = dict(max_iterations=self._max_iterations,
            configured_cap=int(resolve_node_runtime_param(self._nodes[loop_id], 'max_iterations')),
            budget_policy=self._budget_policy)
        with self._navigator.native_loop(loop_id, config) as loop:
            self._emit(dict(type='loop_start', node_id=loop_id, max_iterations=loop.window, planner=loop.planner))
            self._feedback.reset_loop()
            verifier_output = ''
            result = loop.advance(dict(operation='start', iteration=0))
            while True:
                if result['append_feedback']:
                    self._feedback.append_verifier_feedback(verifier_output)
                    emit_native_verdict_result(result['classification'])
                if result['progress'] is not None:
                    entry = result['progress']
                    for key in ('resolved_delta', 'cum_resolved'):
                        entry[key] = None if entry[key] is None else int(entry[key])
                    self._feedback.append_native_progress(entry)
                for effect in result['effects']:
                    if effect['kind'] == 'directive':
                        self._feedback.set_directive(effect['text'])
                    else:
                        event = effect['event']
                        for key in ('remaining', 'resolved_delta'):
                            if key + '_decimal' in event:
                                raw = event.pop(key + '_decimal')
                                event[key] = None if raw is None else int(raw)
                        if event['type'] == 'loop_iteration':
                            if self._abort_check():
                                raise OrchestrationLoopAborted()
                            self._on_iteration_change(event['iteration'])
                        self._emit(event)
                        if event['type'] == 'loop_iteration':
                            self._progress.reset_iteration()
                action = result['action']
                if action == 'halt':
                    self._outcomes.record_loop_exit(node_id=loop_id, reason=result['exit_reason'], iterations=result['iteration'])
                    self._on_iteration_change(0)
                    return context, loop.exit
                if action == 'replan':
                    context = self._run_replan(loop.planner, context, result['defect'], result['replan'])
                    result = loop.advance(dict(operation='replan_done', iteration=result['iteration']))
                    continue
                context = self._walk(loop.body, context, stop_at=loop_id)
                producer = self._progress.aggregate_iteration() or {}
                verifier_output = self._transcript.last_verifier_output(VERIFIER_ROLES)
                verifier_role = self._transcript.last_verifier_role(VERIFIER_ROLES)
                ledger = self._feedback.vu_progress_snapshot()
                previous = next((entry['cum_resolved'] for entry in reversed(ledger) if entry.get('cum_resolved') is not None), None)
                window = min(autopilot_progress_window(), len(ledger) + 2) if verifier_role == 'virtual_user' else 0
                tail = ledger[-(window - 1):] if window >= 2 else []
                tail = [{'resolved_delta': None if entry['resolved_delta'] is None else str(entry['resolved_delta']), 'targets': entry['targets']} for entry in tail]
                result = loop.advance(dict(operation='body_done', iteration=result['iteration'],
                    producer_count=int(producer.get('sc_count') or 0), producer_reported=bool(producer.get('reported')),
                    producer_names=sorted({str(name) for name in producer.get('names', []) if name}),
                    verifier_output=verifier_output or '', verifier_role=verifier_role or '',
                    previous_resolved=None if previous is None else str(previous),
                    verifier_tool_rounds=self._feedback.verifier_tool_rounds(),
                    justification_chars=None if loop.native_justification else len(_strip_machine_tokens(verifier_output or '').strip()) if verifier_role == 'virtual_user' else 0,
                    history_tail=self._feedback.history_snapshot()[-2:], progress_tail=tail, progress_window=window,
                    replan_enabled=replan_enabled(), digit_limit=getattr(sys, 'get_int_max_str_digits', lambda: 0)()))

    def _run_python(self, loop_id: str, context: str) -> tuple[str, str | None]:
        """Run a loop body via Rust step evaluator until convergence or exit."""
        body_entry, exit_node = self._navigator.loop_parts(loop_id)
        planner_id = self._navigator.find_loop_planner(loop_id, body_entry)
        configured_cap = int(resolve_node_runtime_param(self._nodes[loop_id], 'max_iterations'))
        init = _rust_call('loop.init', {
            'loop_id': loop_id, 'planner_id': planner_id,
            'max_iterations': self._max_iterations,
            'configured_cap': configured_cap, 'budget_policy': self._budget_policy,
        })
        state = init['state']
        self._emit(init['start_event'])
        self._feedback.reset_loop()
        zero_streak = 0
        while state['iteration'] < state['cap']:
            if self._abort_check():
                raise OrchestrationLoopAborted()
            iteration = state['iteration'] + 1
            state['iteration'] = iteration
            state['completed_iterations'] = iteration
            self._on_iteration_change(iteration)
            self._emit({'type': 'loop_iteration', 'node_id': loop_id, 'iteration': iteration, 'max': state['cap']})
            self._progress.reset_iteration()
            context = self._walk(body_entry, context, stop_at=loop_id)

            producer = self._progress.aggregate_iteration()
            state['producer_sc_total'] += int((producer or {}).get('sc_count') or 0)
            zero_streak = advance_zero_deliverable_streak(
                zero_streak, reported=bool(producer and producer.get('reported')),
                state_changing=(producer or {}).get('sc_count', 0),
            )
            if should_inject_zero_deliverable(zero_streak) and iteration < state['cap']:
                self._feedback.set_directive(ZERO_DELIVERABLE_DIRECTIVE)
                self._emit({'type': 'zero_deliverable_guard', 'node_id': loop_id, 'iteration': iteration, 'streak': zero_streak})
                zero_streak = 0
                continue

            verifier_output = self._transcript.last_verifier_output(VERIFIER_ROLES)
            verifier_role = self._transcript.last_verifier_role(VERIFIER_ROLES)
            self._feedback.append_verifier_feedback(verifier_output)
            phase, defect = self._classify_verdict(verifier_output, verifier_role=verifier_role)

            remaining = cum_resolved = None
            vu_tool_rounds = justification_chars = 0
            if verifier_role == 'virtual_user':
                progress_entry = self._feedback.record_virtual_user_progress(
                    verifier_output, producer, progress_parser=self._progress_parser,
                )
                _resolved, remaining = self._progress_parser(verifier_output)
                cum_resolved = progress_entry.get('cum_resolved')
                vu_tool_rounds = self._feedback.verifier_tool_rounds()
                if phase == 'blocked':
                    justification_chars = len(_strip_machine_tokens(verifier_output or '').strip())

            stuck_detected = (
                self._feedback.detects_stuck(verifier_role=verifier_role)
                if not state['strategy_nudged'] and iteration < state['cap'] else False
            )
            no_progress_window = (
                self._feedback.no_progress_window()
                if verifier_role == 'virtual_user' and not state['strategy_nudged'] and not stuck_detected and iteration < state['cap']
                else 0
            )
            step = _rust_call('loop.evaluate_iteration', {
                'state': state, 'verifier_role': verifier_role or '',
                'phase': phase or '', 'defect': defect,
                'remaining': remaining, 'cum_resolved': cum_resolved,
                'latest_cum_resolved': self._latest_cum_resolved(),
                'vu_tool_rounds': vu_tool_rounds, 'justification_chars': justification_chars,
                'stuck_detected': stuck_detected, 'no_progress_window': no_progress_window,
            })
            state = step['state']
            for directive in step['directives']:
                self._feedback.set_directive(directive)
            for event in step['events']:
                self._emit(event)
            if step['action'] == 'break':
                break
            if step['action'] == 'replan':
                context = self._run_replan(planner_id, context, defect, step['replan'])

        exit_reason = _rust_call('loop.finalize_exit_reason', {'state': state})
        self._outcomes.record_loop_exit(
            node_id=loop_id, reason=exit_reason, iterations=state['completed_iterations'],
        )
        self._on_iteration_change(0)
        return context, exit_node

    def _latest_cum_resolved(self) -> int | None:
        for entry in reversed(self._feedback.vu_progress_snapshot()):
            value = entry.get('cum_resolved')
            if value is not None:
                return int(value)
        return None


__all__ = [
    'DIMINISHING_RETURNS_DIRECTIVE', 'GOAL_BLOCKED_CHALLENGE_DIRECTIVE',
    'GOAL_BLOCKED_JUSTIFICATION_DIRECTIVE', 'GOAL_BLOCKED_MIN_JUSTIFICATION_CHARS',
    'GOAL_BLOCKED_REMAINING_DIRECTIVE', 'GOAL_BUDGET_CHECKPOINT_DIRECTIVE',
    'MAX_REPLANS', 'MAX_ZERO_DELIVERABLE_TURNS', 'REPEATED_FEEDBACK_DIRECTIVE',
    'OrchestrationLoopAborted', 'OrchestrationLoopRuntime', 'ZERO_DELIVERABLE_DIRECTIVE',
]
