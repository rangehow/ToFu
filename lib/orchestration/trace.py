"""Bounded per-node trace recorder for orchestration runs (Rust-backed)."""

from __future__ import annotations

import threading
import time
from collections.abc import Callable
from typing import Any

from lib.log import get_logger
from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.wire_formats import TRACE_FORMAT as TRACE_CONTRACT_FORMAT

logger = get_logger(__name__)

TRACE_INPUT_CHARS = 8000
TRACE_OUTPUT_CHARS = 16000
TRACE_ERROR_CHARS = 4000
TRACE_HISTORY_ENTRIES = 12
TRACE_STATUS_MAP = {
    'running': 'running', 'completed': 'done', 'failed': 'error',
    'done': 'done', 'error': 'error',
}
TRACE_ACTIVITY_FIELDS = {
    'stateChanging': 'state_changing',
    'exploratory': 'exploratory',
    'stateChangingTools': 'state_changing_tools',
}


def trace_activity_snapshot(
    *,
    state_changing: object = 0,
    exploratory: object = 0,
    state_changing_tools: object = None,
) -> dict:
    return _rust_call('events.trace_activity_snapshot', {
        'state_changing': state_changing,
        'exploratory': exploratory,
        'state_changing_tools': list(state_changing_tools)
        if isinstance(state_changing_tools, (list, tuple)) else None,
    })


def trace_contract() -> dict:
    return _rust_call('events.trace_contract', {})


def trace_contract_schema() -> dict:
    return _rust_call('events.trace_contract_schema', {})


class OrchestrationTraceRecorder:
    """Thread-safe, bounded trace store for one executor instance."""

    def __init__(
        self,
        *,
        emit: Callable[[dict], None],
        lock: Any | None = None,
        input_chars: int = TRACE_INPUT_CHARS,
        output_chars: int = TRACE_OUTPUT_CHARS,
        error_chars: int = TRACE_ERROR_CHARS,
    ):
        self._emit = emit
        self._lock = lock or threading.Lock()
        self._input_chars = max(1, int(input_chars))
        self._output_chars = max(1, int(output_chars))
        self._error_chars = max(1, int(error_chars))
        self._entries: list[dict] = []
        self._sequence = 0

    def capture(
        self,
        node: dict,
        *,
        iteration: int,
        brief: str,
        input_context: str,
        output: str,
        status: str,
        error: str,
        elapsed: float,
        emits: str,
        isolation: str,
        state_changing: int = 0,
        exploratory: int = 0,
        state_changing_tools: list | None = None,
        subflow: bool = False,
        thinking: str = '',
    ) -> None:
        """Capture and emit one self-contained trace entry; never raise."""
        try:
            entry = _rust_call('events.build_trace_entry', {
                'seq': 0,
                'node': node,
                'iteration': iteration,
                'brief': brief or '',
                'input_context': input_context or '',
                'output': output or '',
                'status': status,
                'error': error or '',
                'elapsed': float(elapsed),
                'emits': emits,
                'isolation': isolation,
                'state_changing': state_changing,
                'exploratory': exploratory,
                'state_changing_tools': state_changing_tools,
                'subflow': bool(subflow),
                'thinking': thinking or '',
                'input_chars': self._input_chars,
                'output_chars': self._output_chars,
                'error_chars': self._error_chars,
                'ts': _now_iso(),
            })
            with self._lock:
                self._sequence += 1
                entry['seq'] = self._sequence
                self._entries.append(entry)
            self._emit({'type': 'step_trace', **entry})
        except Exception as exc:
            logger.debug(
                '[FlowTrace] capture failed for %s: %s', node.get('id'), exc)

    def snapshot(self) -> list[dict]:
        with self._lock:
            return list(self._entries)


def _now_iso() -> str:
    return time.strftime('%Y-%m-%dT%H:%M:%S')


__all__ = [
    'TRACE_CONTRACT_FORMAT', 'TRACE_ERROR_CHARS', 'TRACE_HISTORY_ENTRIES',
    'TRACE_INPUT_CHARS', 'TRACE_OUTPUT_CHARS', 'TRACE_ACTIVITY_FIELDS',
    'TRACE_STATUS_MAP', 'OrchestrationTraceRecorder',
    'trace_activity_snapshot', 'trace_contract', 'trace_contract_schema',
]
