"""Canonical task completion projection for Flow-backed chat runs (Rust-backed)."""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

from lib.agent_core.events import EventType, build_event
from lib.log import get_logger
from lib.orchestration._rust_bridge import call as _rust_call

logger = get_logger(__name__)


class OrchestrationChatFlowCompletion:
    """Prepare and finish one chat task from a normalized flow outcome."""

    def __init__(
        self, task: dict, *, projection: str, outcome: Any, messages: list[dict],
        task_event_sink: Any, turn_persistence: Any,
        append_event: Callable[[dict, dict], None],
        persist_task_result: Callable[[dict], None],
        notify_terminal: Callable[[dict], None],
        stamp_terminal: Callable[..., bool],
    ):
        self._task, self._projection, self._outcome = task, projection, outcome
        self._messages, self._task_event_sink, self._turn_persistence = messages, task_event_sink, turn_persistence
        self._append_event, self._persist_task_result = append_event, persist_task_result
        self._notify_terminal, self._stamp_terminal = notify_terminal, stamp_terminal
        self._prepared = self._finished = False

    @property
    def terminal(self):
        return self._outcome.terminal_outcome

    @property
    def iterations(self) -> int:
        return int(self._outcome.result.get('agents_run') or 0)

    def _final_assistant(self) -> str:
        return _rust_call('chat.final_assistant_text', {
            'messages': self._messages, 'fallback_final': str(self._outcome.result.get('final') or ''),
        })

    def _capture_trace(self) -> None:
        executor = self._outcome.executor
        if executor is None:
            self._task.setdefault('_flow_trace', [])
            return
        try:
            self._task['_flow_trace'] = executor.trace
        except Exception as exc:
            logger.debug('[FlowChat] trace capture failed task=%s: %s', str(self._task.get('id') or ''), exc)
            self._task.setdefault('_flow_trace', [])

    def prepare(self):
        if self._prepared:
            return self.terminal
        terminal = self.terminal
        if terminal.runtime_error and terminal.chat_status == 'error':
            self._task['error'] = terminal.error_envelope
        native = self._task.get('_nativePreparedInvocation')
        if native is not None:
            from lib.tasks_pkg.native_invocation import NativePreparedInvocation
            if not isinstance(native, NativePreparedInvocation):
                raise ValueError('Flow native execution owner is not issued')
            native.finalize_flow_accounting(self._task)
        self._capture_trace()
        self._task['_flow_turns'] = self._messages
        settled = self._turn_persistence.finalize()
        if settled is False and self._messages:
            from lib.conversation_sync.attempt_identity import is_conversation_attempt
            from lib.orchestration.graph import FlowEventDeliveryError
            if is_conversation_attempt(self._task):
                raise FlowEventDeliveryError('Final Flow output was not committed')
        self._task_event_sink.replace_content(self._final_assistant())
        self._prepared = True
        return terminal

    def finish(self):
        self.prepare()
        if self._finished:
            return self.terminal
        terminal = self.terminal
        outcome = terminal.as_dict()
        self._task['_orchestration_outcome'] = outcome
        if not self._stamp_terminal(
            self._task, status=terminal.chat_status,
            finish_reason=terminal.finish_reason, flow_reason=terminal.stop_reason,
        ):
            self._finished = True
            return terminal
        events = _rust_call('chat.build_terminal_events', {
            'iterations': self.iterations, 'stop_reason': terminal.stop_reason,
            'finish_reason': terminal.finish_reason, 'projection': self._projection,
            'outcome': outcome, 'usage': self._task.get('usage') or {},
            'error': self._task.get('error'), 'model': self._task.get('model'),
        })
        self._append_event(self._task, build_event(EventType.FLOW_COMPLETE, **events['flow_complete']))
        self._append_event(self._task, build_event(EventType.DONE, **events['done']))
        self._persist_task_result(self._task)
        self._notify_terminal(self._task)
        self._finished = True
        return terminal


__all__ = ['OrchestrationChatFlowCompletion']
