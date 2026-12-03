"""Application result for one bounded durable-run replay page (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.run_lifecycle_policy import RunLifecycle
from lib.task_replay.task_replay import TASK_REPLAY_CAUGHT_UP_FIELD, TaskReplayPage


@dataclass(frozen=True)
class RunReplayResult(TaskReplayPage):
    run: dict | None = None
    caught_up: bool = True

    def payload(self, extras: dict | None = None) -> dict:
        additions = dict(extras or {})
        additions[TASK_REPLAY_CAUGHT_UP_FIELD] = bool(self.caught_up)
        if self.done and self.caught_up and self.run is not None:
            additions['run'] = self.run
        return super().payload(additions)


def normalize_run_replay_cursor(cursor: int) -> int:
    return int(_rust_call('service.normalize_run_replay_cursor', {'cursor': cursor}))


def project_run_replay_result(
    *, run: dict, requested_cursor: int, events: list[dict], next_cursor: int,
    cursor_reset: bool, caught_up: bool,
) -> RunReplayResult:
    lifecycle = RunLifecycle.from_run(run)
    return RunReplayResult(
        events=events, next_cursor=next_cursor, run_status=lifecycle.status,
        done=lifecycle.terminal, requested_cursor=requested_cursor,
        cursor_reset=cursor_reset, run=run, caught_up=bool(caught_up),
    )


__all__ = ['RunReplayResult', 'normalize_run_replay_cursor', 'project_run_replay_result']
