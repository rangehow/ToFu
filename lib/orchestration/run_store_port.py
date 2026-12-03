"""Structural persistence port for durable orchestration runs."""

from __future__ import annotations

from collections.abc import Iterator
from dataclasses import dataclass
from typing import Protocol, cast

ORCHESTRATION_RUN_EVENT_PAGE_LIMIT = 2000


@dataclass(frozen=True)
class RunEventPage:
    events: list[dict]
    next_cursor: int
    cursor_reset: bool = False
    caught_up: bool = True

    def __iter__(self) -> Iterator[list[dict] | int | bool]:
        yield self.events
        yield self.next_cursor
        yield self.cursor_reset


class OrchestrationRunStoreError(RuntimeError):
    """The durable-run store is unavailable or a read could not complete."""


class OrchestrationRunStorePort(Protocol):
    def new_run_id(self) -> str: ...
    def create_run(self, run_id: str, *, definition: dict, input_text: str = '', orch_id: str = '',
                   name: str = '', created_by: str = '') -> bool: ...
    def get_run(self, run_id: str) -> dict | None: ...
    def list_runs(self, *, status: str = '', orch_id: str = '', limit: int = 50) -> list[dict]: ...
    def append_event(self, run_id: str, seq: int, event: dict) -> bool: ...
    def claim_event(self, run_id: str, seq: int, event: dict, status: str = '') -> bool: ...
    def project_event(self, run_id: str, seq: int, event: dict, status: str = '') -> bool: ...
    def get_event_page(self, run_id: str, cursor: int = 0) -> RunEventPage: ...
    def update_status(self, run_id: str, status: str, *, final: str | None = None,
                      error: dict | str | None = None) -> bool: ...
    def retire_interrupted_runs(self, error: dict | str) -> int | None: ...
    def delete_run(self, run_id: str) -> bool: ...


_REQUIRED_METHODS = (
    'new_run_id', 'create_run', 'get_run', 'list_runs', 'append_event',
    'project_event', 'claim_event', 'get_event_page', 'update_status',
    'retire_interrupted_runs', 'delete_run',
)


def bind_orchestration_run_store(candidate: object) -> OrchestrationRunStorePort:
    missing = [n for n in _REQUIRED_METHODS if not callable(getattr(candidate, n, None))]
    if missing:
        raise TypeError('invalid orchestration run store; missing callable(s): ' + ', '.join(missing))
    return cast(OrchestrationRunStorePort, candidate)


__all__ = [
    'ORCHESTRATION_RUN_EVENT_PAGE_LIMIT', 'RunEventPage',
    'OrchestrationRunStoreError', 'OrchestrationRunStorePort', 'bind_orchestration_run_store',
]
