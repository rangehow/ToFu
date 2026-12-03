"""Top-level lifecycle boundary for one orchestration graph execution (Rust-backed)."""

from __future__ import annotations

import time
from collections.abc import Callable, Mapping
from typing import Protocol

from lib.log import get_logger
from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.graph import FlowEventDeliveryError, FlowExecutionError
from lib.orchestration.outcome_domain import TerminalOutcome

logger = get_logger(__name__)


class OrchestrationExecutionNavigatorPort(Protocol):
    def find_start(self) -> str: ...


class OrchestrationExecutionDataflowPort(Protocol):
    def set_initial_context(self, context: str) -> None: ...


class OrchestrationExecutionOutcomePort(Protocol):
    def classify(self, engine_status: str, *, error: str = '', failure_kind: str = '') -> TerminalOutcome: ...
    def loop_exits_snapshot(self) -> list[dict]: ...
    def artifacts_snapshot(self) -> list[dict]: ...


class OrchestrationExecutionSnapshotPort(Protocol):
    def snapshot(self) -> list[dict]: ...


class OrchestrationExecutionRuntime:
    """Execute a graph walk inside the canonical top-level lifecycle."""

    def __init__(
        self, *, definition: Mapping, nodes: Mapping[str, dict],
        navigator: OrchestrationExecutionNavigatorPort,
        dataflow: OrchestrationExecutionDataflowPort,
        outcomes: OrchestrationExecutionOutcomePort,
        transcript: OrchestrationExecutionSnapshotPort,
        trace: OrchestrationExecutionSnapshotPort,
        walk: Callable[[str, str], str], agents_run: Callable[[], int],
        emit: Callable[[dict], None],
        abort_errors: tuple[type[BaseException], ...],
        structural_errors: tuple[type[BaseException], ...] = (FlowExecutionError,),
        clock: Callable[[], float] = time.monotonic,
        propagate_delivery_errors: bool = False,
    ) -> None:
        self._definition, self._nodes, self._navigator = definition, nodes, navigator
        self._dataflow, self._outcomes = dataflow, outcomes
        self._transcript, self._trace = transcript, trace
        self._walk, self._agents_run, self._emit = walk, agents_run, emit
        self._abort_errors, self._structural_errors = abort_errors, structural_errors
        self._clock, self._propagate_delivery_errors = clock, propagate_delivery_errors

    def run(self, *, initial_context: str = '') -> dict:
        start = self._navigator.find_start()
        plan = _rust_call('engine.execution_start_plan', {
            'definition': dict(self._definition), 'nodes': dict(self._nodes),
            'start_id': start, 'initial_context': initial_context or '',
        })
        context = plan['context']
        self._dataflow.set_initial_context(context)
        started = self._clock()
        self._emit({'type': 'flow_start', **plan['flow_start_event']})

        status, final, error, failure_kind = 'completed', '', None, ''
        try:
            final = self._walk(start, context)
        except self._abort_errors:
            status, error = 'aborted', 'aborted'
        except self._structural_errors as exc:
            status, error, failure_kind = 'failed', str(exc), 'structural'
            logger.error('[FlowEngine] structural failure: %s', exc)
        except Exception as exc:
            if self._propagate_delivery_errors and isinstance(exc, FlowEventDeliveryError):
                raise
            status, error, failure_kind = 'failed', f'{type(exc).__name__}: {exc}', 'exception'
            logger.error('[FlowEngine] run crashed: %s', exc, exc_info=True)

        terminal = self._outcomes.classify(status, error=error or '', failure_kind=failure_kind)
        fin = _rust_call('engine.execution_finish_plan', {
            'terminal': terminal.as_dict(), 'agents_run': self._agents_run(),
            'elapsed': float(self._clock() - started), 'final_output': final, 'error': error,
        })
        self._emit({'type': 'flow_complete', **fin['flow_complete_event']})
        return {
            **fin['result_base'],
            'transcript': self._transcript.snapshot(),
            'trace': self._trace.snapshot(),
            'loop_exits': self._outcomes.loop_exits_snapshot(),
            'artifacts': self._outcomes.artifacts_snapshot(),
        }


__all__ = [
    'OrchestrationExecutionDataflowPort', 'OrchestrationExecutionNavigatorPort',
    'OrchestrationExecutionOutcomePort', 'OrchestrationExecutionRuntime',
    'OrchestrationExecutionSnapshotPort',
]
