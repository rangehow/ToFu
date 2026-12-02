"""Pure lifecycle policy for durable orchestration-run mutations (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.mutation_result import RunMutationResult
from lib.orchestration.run_status import (
    INITIAL_RUN_STATUS,
    is_terminal_run_status,
)


@dataclass(frozen=True)
class RunLifecycle:
    status: str
    terminal: bool

    @classmethod
    def from_run(cls, run: dict) -> RunLifecycle:
        status = str(run.get('status') or INITIAL_RUN_STATUS)
        return cls(
            status=status,
            terminal=bool(run.get('terminal')) or is_terminal_run_status(status),
        )


def classify_transition(
    run_id: str,
    requested_status: str,
    *,
    committed: bool,
    current: dict | None = None,
    final: str | None = None,
    error: dict | str | None = None,
) -> RunMutationResult:
    res = _rust_call('lifecycle.classify_transition', {
        'run_id': run_id,
        'requested_status': requested_status,
        'committed': bool(committed),
        'current': current,
        'final': final,
        'error': error,
    })
    return RunMutationResult(**res)


def abort_precondition(
    run_id: str,
    current: dict | None,
) -> RunMutationResult | None:
    res = _rust_call('lifecycle.abort_precondition', {
        'run_id': run_id, 'current': current,
    })
    return RunMutationResult(**res) if res is not None else None


def abort_runtime_conflict(run_id: str, current: dict) -> RunMutationResult:
    res = _rust_call('lifecycle.abort_runtime_conflict', {
        'run_id': run_id, 'current': current,
    })
    return RunMutationResult(**res)


def classify_abort_transition(
    run_id: str,
    previous: dict,
    transition: RunMutationResult,
) -> RunMutationResult:
    res = _rust_call('lifecycle.classify_abort_transition', {
        'run_id': run_id,
        'previous': previous,
        'transition': transition._wire(),
    })
    return RunMutationResult(**res)


def delete_precondition(
    run_id: str,
    current: dict | None,
) -> RunMutationResult | None:
    res = _rust_call('lifecycle.delete_precondition', {
        'run_id': run_id, 'current': current,
    })
    return RunMutationResult(**res) if res is not None else None


def classify_delete_commit(
    run_id: str,
    current: dict,
    *,
    deleted: bool,
) -> RunMutationResult:
    res = _rust_call('lifecycle.classify_delete_commit', {
        'run_id': run_id, 'current': current, 'deleted': bool(deleted),
    })
    return RunMutationResult(**res)


__all__ = [
    'RunLifecycle', 'classify_transition', 'abort_precondition',
    'abort_runtime_conflict', 'classify_abort_transition',
    'delete_precondition', 'classify_delete_commit',
]
