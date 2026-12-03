"""Live and durable orchestration event fan-out (Rust-backed)."""

from __future__ import annotations

from collections.abc import Callable
import threading

from lib.agent_core.publication import check_publication, commit_child_publication
from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.durable_projection import DurableProjectionError
from lib.orchestration.runtime_header_projection import RuntimeHeaderProjectionState


class FlowEventSink:
    """Fan one engine event into live and optional durable projections."""

    def __init__(self, live_append: Callable[[dict], int | None], *,
                 durable_project: Callable[[int, dict, str], None] | None = None,
                 persist_deltas: bool = False):
        self._live_append = live_append
        self._durable_project = durable_project
        self._persist_deltas = bool(persist_deltas)
        self._header = RuntimeHeaderProjectionState()
        self._lock = threading.Lock()

    def __call__(self, event: dict) -> None:
        with self._lock:
            check_publication()
            plan = _rust_call('service.event_sink_plan', {
                'event': event, 'persist_deltas': self._persist_deltas,
                'has_durable': self._durable_project is not None,
            })
            seq = self._live_append(plan['live_event'])
            event_type = plan['event_type']
            status = commit_child_publication(lambda: self._header.consume(event_type, event))
            if plan['should_persist']:
                if seq is None:
                    raise DurableProjectionError(
                        f'live runtime did not assign a sequence to durable orchestration event {event_type!r}')
                check_publication()
                self._durable_project(seq, event, status)  # type: ignore[misc]
            elif status and self._durable_project is not None:
                raise DurableProjectionError(f'run-header lifecycle event is not durable: {event_type!r}')


__all__ = ['FlowEventSink']
