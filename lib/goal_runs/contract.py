"""Machine-readable lifecycle and policy contract for chat Goal Mode (Rust-backed)."""

from __future__ import annotations

from typing import Final

from lib.agent_core.account_frontier_contract import FORMAT as GOAL_ACCOUNT_FRONTIER_FORMAT
from lib.billing import _rust_bridge
from lib.orchestration.loop_policy import BUDGET_POLICY_CHECKPOINT_EXTEND, MAX_EXECUTOR_MAX_ITERATIONS, bounded_executor_iterations

GOAL_RUN_FORMAT: Final = 'tofu.goal-run/v1'
GOAL_RUN_CREATED_BY: Final = 'chat_goal_mode'
GOAL_RUN_ORCHESTRATION_PREFIX: Final = 'chat-goal:'
GOAL_RUN_ID_PREFIX: Final = 'goal_'
MAX_GOAL_OBJECTIVE_CHARS: Final = 48_000
DEFAULT_GOAL_MAX_ITERATIONS: Final = 40
MAX_GOAL_MAX_ITERATIONS: Final = MAX_EXECUTOR_MAX_ITERATIONS
GOAL_WORKER_CONTEXT_POLICY: Final = 'conversation'
GOAL_EXECUTION_LAUNCH_FORMAT: Final = 'tofu.goal-execution-launch/v2'
GOAL_EXECUTION_LAUNCH_FORMATS: Final = ('tofu.goal-execution-launch/v1', GOAL_EXECUTION_LAUNCH_FORMAT)
GOAL_WORKER_STATE_KEYS: Final = ('_todoState', '_todos')
GOAL_RUN_STATUS_ORDER: Final = ('active', 'completed', 'blocked', 'failed', 'cancelled')
GOAL_RUN_TERMINAL_STATUSES: Final = frozenset({'completed', 'blocked', 'failed', 'cancelled'})
GOAL_RUN_REASON_ORDER: Final = (
    'started', 'objective_verified', 'iteration_budget_exhausted', 'execution_budget_exhausted',
    'no_verified_progress', 'verifier_declared_blocked', 'human_stop', 'superseded_by_human',
    'superseded_by_new_goal', 'conversation_deleted', 'runtime_shutdown', 'worker_lost',
    'execution_unavailable', 'runtime_failure',
)
GOAL_RUN_REASONS_BY_STATUS: Final = {
    'completed': frozenset({'objective_verified'}),
    'blocked': frozenset({'iteration_budget_exhausted', 'execution_budget_exhausted', 'no_verified_progress', 'verifier_declared_blocked'}),
    'failed': frozenset({'worker_lost', 'execution_unavailable', 'runtime_failure'}),
    'cancelled': frozenset({'human_stop', 'superseded_by_human', 'superseded_by_new_goal', 'conversation_deleted', 'runtime_shutdown'}),
}
GOAL_POLICY_DIRECTIVE: Final = (
    'Pursue the stated objective for durable long-term benefit. Diagnose and fix root causes, '
    'require concrete verification evidence, and do not substitute a temporary patch when a robust '
    'maintainable solution is within the delegated scope. Never shrink, narrow, or redefine the '
    'objective to fit what is easy to finish now: work is aligned only when it makes the full '
    'requested end state more true, and a smaller, safer, or easier-to-verify substitute that '
    'preserves a different end state is misaligned. Completion means the complete original scope '
    'is true and verified, not the largest subset that fits the moment.'
)


def goal_execution_launch_contract() -> dict:
    return _rust_bridge.call('goal_execution_launch_contract')


def goal_run_policy() -> dict:
    return _rust_bridge.call('goal_run_policy')


def goal_iteration_budget(value: object = None) -> int:
    return bounded_executor_iterations(value, default=DEFAULT_GOAL_MAX_ITERATIONS)


def goal_run_contract() -> dict:
    return _rust_bridge.call('goal_run_contract')


def goal_run_contract_schema() -> dict:
    from lib.orchestration.contract_schema import contract_snapshot_schema
    return contract_snapshot_schema(goal_run_contract())


def is_valid_goal_transition(status: object, reason: object) -> bool:
    return isinstance(status, str) and isinstance(reason, str) and bool(_rust_bridge.call('goal_is_valid_transition', {'status': status, 'reason': reason}))


def goal_orchestration_id(conversation_id: str) -> str:
    return str(_rust_bridge.call('goal_orchestration_id', {'conversation_id': str(conversation_id or '')}))


def goal_run_id_for_task(task_id: str) -> str:
    return str(_rust_bridge.call('goal_run_id_for_task', {'task_id': str(task_id or '')}))


def storage_status_for_goal_status(status: str) -> str:
    return str(_rust_bridge.call('goal_storage_status', {'status': status if isinstance(status, str) else ''}))


def goal_status_from_storage(status: str) -> str:
    return str(_rust_bridge.call('goal_status_from_storage', {'status': str(status or '')}))


def terminal_goal_transition(category: str, *, stop_reason: str = '', abort_reason: str = '') -> tuple[str, str]:
    pair = _rust_bridge.call('goal_terminal_transition', {'category': str(category or ''), 'stop_reason': str(stop_reason or ''), 'abort_reason': str(abort_reason or '')})
    return str(pair[0]), str(pair[1])


__all__ = [
    'GOAL_POLICY_DIRECTIVE', 'DEFAULT_GOAL_MAX_ITERATIONS', 'GOAL_RUN_CREATED_BY', 'GOAL_EXECUTION_LAUNCH_FORMAT',
    'GOAL_EXECUTION_LAUNCH_FORMATS', 'GOAL_WORKER_STATE_KEYS', 'GOAL_RUN_FORMAT', 'GOAL_RUN_ID_PREFIX',
    'GOAL_RUN_ORCHESTRATION_PREFIX', 'GOAL_RUN_REASON_ORDER', 'GOAL_RUN_REASONS_BY_STATUS', 'GOAL_RUN_STATUS_ORDER',
    'GOAL_RUN_TERMINAL_STATUSES', 'MAX_GOAL_OBJECTIVE_CHARS', 'MAX_GOAL_MAX_ITERATIONS', 'goal_iteration_budget',
    'goal_execution_launch_contract', 'is_valid_goal_transition', 'goal_orchestration_id', 'goal_run_contract',
    'goal_run_contract_schema', 'goal_run_id_for_task', 'goal_run_policy', 'goal_status_from_storage',
    'storage_status_for_goal_status', 'terminal_goal_transition',
]
