"""Publish Flow-backed chat events through the parent's Turn authority (Rust-backed)."""

from __future__ import annotations

from contextlib import contextmanager, nullcontext
import threading
from typing import Callable

from lib.agent_core.publication import ChildPublicationRevoked, check_publication, publication_commit
from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.graph import FlowEventDeliveryError

_FINAL_TURN_EVENTS = frozenset({'flow_planner_done', 'flow_critic_msg'})


class OrchestrationChatTaskEventSink:
    """Callable live-event port for one Flow-backed chat task."""

    def __init__(self, task: dict, append_event: Callable[[dict, dict], None]):
        self._task, self._append_event = task, append_event
        self._source: dict | None = None
        self._bind_lock = threading.Lock()
        task['_flowLiveOutputPort'] = self.bind_output_source

    @contextmanager
    def _content_lock(self):
        with self._task.get('content_lock') or nullcontext():
            with publication_commit():
                yield

    def _reset_turn_content(self) -> None:
        with self._content_lock():
            self._task['content'] = ''
            self._task['thinking'] = ''

    @contextmanager
    def bind_output_source(self, child: dict):
        with self._bind_lock:
            bound = self._source is None
            if bound:
                self._source = child
        try:
            yield bound
        finally:
            if bound:
                try:
                    self._hand_off_final_output(child)
                finally:
                    with self._bind_lock:
                        self._source = None

    def _hand_off_final_output(self, child: dict) -> None:
        fence = child.get('_invocationPublicationFence')
        if fence is None:
            self._adopt_output()
            return
        try:
            fence.deliver(lambda _event: self._adopt_output(), None)
        except ChildPublicationRevoked:
            pass

    def _adopt_output(self) -> None:
        child = self._source
        if child is None:
            return
        with child.get('content_lock') or nullcontext():
            content, thinking = child.get('content') or '', child.get('thinking') or ''
            rounds = [dict(r) for r in child.get('toolRounds') or () if isinstance(r, dict)]
            segments = list(child['segments']) if isinstance(child.get('segments'), list) else None
        with self._content_lock():
            self._task.update(content=content, thinking=thinking, toolRounds=rounds)
            if segments is None:
                self._task.pop('segments', None)
            else:
                self._task['segments'] = segments

    def _finalize_turn(self, event: dict) -> None:
        with self._content_lock():
            res = _rust_call('chat.sink_finalize_turn', {
                'event': event, 'cur_content': self._task.get('content') or '',
                'cur_thinking': self._task.get('thinking') or '',
            })
            self._task['content'], self._task['thinking'] = res['content'], res['thinking']

    def replace_content(self, content: str) -> None:
        with self._content_lock():
            self._task['content'] = str(content or '')

    def __call__(self, event: dict) -> None:
        check_publication()
        event_type = str(event.get('type') or '')
        if self._task.get('_flowTurnStartFailed') and event_type != 'flow_iteration':
            raise RuntimeError('Flow phase has no writable Turn authority')
        if event_type == 'flow_iteration':
            from lib.orchestration.chat_live_turn import begin_live_flow_turn
            try:
                begin_live_flow_turn(self._task, event)
                self._task.pop('_flowTurnStartFailed', None)
            except Exception as exc:
                abort = self._task.get('abort_event')
                if abort is not None:
                    abort.set()
                self._task['_flowTurnStartFailed'] = True
                raise FlowEventDeliveryError(f'Could not admit the next Goal turn: {exc}') from exc
            plan = _rust_call('chat.sink_flow_iteration_plan', {
                'event': event, 'prev_phase': str(self._task.get('_flow_phase') or 'working'),
            })
            self._task['_flow_phase'] = plan['phase']
            self._task['_flow_iteration'] = plan['iteration']
            self._task['_flow_current_turn'] = plan['current_turn']
            self._task['toolRounds'] = []
            self._task.pop('segments', None)
            self._reset_turn_content()
        elif event_type in _FINAL_TURN_EVENTS:
            self._finalize_turn(event)
        else:
            self._adopt_output()
        check_publication()
        self._append_event(self._task, event)


__all__ = ['OrchestrationChatTaskEventSink']
