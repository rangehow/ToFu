"""Capability contracts shared by task-runtime consumers."""

from __future__ import annotations

from typing import Protocol


class TaskReplayRuntimePort(Protocol):
    def poll(self, task_id: str, cursor: int = 0) -> dict: ...
    def get_owned(self, task_id: str, *, user_id: int) -> dict | None: ...


class TaskAbortRuntimePort(Protocol):
    def abort_owned(self, task_id: str, *, user_id: int) -> bool: ...
    def get_owned(self, task_id: str, *, user_id: int) -> dict | None: ...


class TaskRouteRuntimePort(TaskReplayRuntimePort, TaskAbortRuntimePort, Protocol):
    kind: str


__all__ = ['TaskReplayRuntimePort', 'TaskAbortRuntimePort', 'TaskRouteRuntimePort']
