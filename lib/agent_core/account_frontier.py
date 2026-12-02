"""Whole shared-account observations, independent of stores and effect recovery (Rust-backed)."""

from typing import Any

from lib.agent_core import _rust_bridge
from lib.agent_core.account_frontier_contract import FORMAT, SCHEMA


def validate_frontier(value: Any) -> dict[str, Any]:
    return _rust_bridge.call('frontier_validate', {'value': value})


def capture_frontier(budget: Any, *, version: Any, reason: Any, actor_rebinding: Any = None) -> dict[str, Any]:
    """Caller holds the existing budget lock; observe without resolving debt via Rust."""
    if type(version) is not int or not 1 <= version <= SCHEMA['properties']['version']['maximum'] or reason not in SCHEMA['properties']['reason']['enum']:
        raise ValueError('Execution account frontier version or reason is invalid')
    root = budget._active[budget.root_id]
    owner = root.get('_userId')
    if type(owner) is not int or owner < 1:
        raise ValueError('Execution budget snapshot requires its owned account')
    if any(
        not isinstance(task_id, str)
        or type(task.get('_userId')) is not int
        or task['_userId'] != owner
        or task.get('_executionBudget') is not budget
        or task.get('id') != task_id
        or type(budget._control_tool_calls.get(task_id)) is not int
        or budget._control_tool_calls[task_id] < 0
        for task_id, task in budget._active.items()
    ) or type(budget._tool_calls) is not int or budget._tool_calls < 0:
        raise ValueError('Execution account frontier contains a foreign participant')
    source = budget._replayed_actor_frontier
    return _rust_bridge.call(
        'budget_build_frontier',
        {
            'budget': budget._rust_state(),
            'version': version,
            'reason': reason,
            'owner': owner,
            'root_known': root.get('_executionActualsComplete') is not False,
            'pending_actors': budget._pending_actor_prefixes,
            'replayed_source_root': source['snapshot']['root_task_id'] if source is not None else None,
            'replayed_source_version': source['version'] if source is not None else None,
            'actor_rebinding': actor_rebinding,
        },
    )


def validate_recovery_transition(previous: Any, current: Any) -> None:
    """Unbound paid actors cannot disappear under an unrelated account boundary (Rust-backed)."""
    _rust_bridge.call(
        'frontier_validate_recovery_transition',
        {'previous': previous, 'current': current},
    )
