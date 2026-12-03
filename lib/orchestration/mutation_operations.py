"""Runtime and one-shot resolver adapters for orchestration mutations (Rust-backed)."""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

from lib.identity import require_user_id
from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.mutation_result import MUTATION_NOT_FOUND, OrchestrationMutationResult
from lib.task_replay.task_runtime_ports import TaskAbortRuntimePort


def resolved_mutation(action: str, target_id: str,
                      resolver: Callable[[], Any]) -> OrchestrationMutationResult:
    resolved = bool(resolver())
    return OrchestrationMutationResult(
        resolved, '' if resolved else MUTATION_NOT_FOUND, action=action, target_id=target_id)


def runtime_abort_mutation(runtime: TaskAbortRuntimePort, task_id: str,
                           owner_user_id: int) -> OrchestrationMutationResult:
    owner_user_id = require_user_id(owner_user_id, context='orchestration runtime mutation owner')
    aborted = bool(runtime.abort_owned(task_id, user_id=owner_user_id))
    task = None if aborted else runtime.get_owned(task_id, user_id=owner_user_id)
    return OrchestrationMutationResult(**_rust_call('service.classify_runtime_abort', {
        'task_id': str(task_id or ''), 'aborted': aborted, 'task': task,
    }))


__all__ = ['resolved_mutation', 'runtime_abort_mutation']
