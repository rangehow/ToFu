"""Rebind prepaid actor prefixes on the existing shared ExecutionBudget (Rust-backed)."""

from typing import Any

from lib.agent_core import _rust_bridge
from lib.cost import observed_usage_totals


def pending_actor_tools(
    budget: Any, state: dict[str, Any], *, task: dict[str, Any], owner: int,
    source_task_id: str, count: Any, counter_policy: dict[str, Any],
) -> dict[str, Any]:
    """Validate the untouched acknowledged actor prefix via Rust; caller holds its lock."""
    if (
        type(count) is not int or count <= 0
        or budget.recovered_actor_prefix_tokens(task, owner=owner) is None
        or (budget._rebound_actor_sources or {}).get(task['id']) != source_task_id
        or callable(budget._tool_observer)
    ):
        raise ValueError('Pending actor tools require their acknowledged unobserved source')
    original = budget._replayed_actor_frontier
    current = budget.capture_actor_account(owner=owner, task=task, counter_policy=counter_policy)
    return _rust_bridge.call(
        'budget_validate_pending_actor_tools',
        {
            'state': state, 'current': current, 'prefix': original['actors'][source_task_id],
            'source_root_task_id': original['snapshot']['root_task_id'], 'count': count,
        },
        sanitize=True,
    )


def reconcile_actor_tools(
    budget: Any, state: dict[str, Any], *, task: dict[str, Any], owner: int, source_task_id: str, count: int,
) -> None:
    """Account only proven unpaid calls; existing Goal cuts own durability."""
    proof = pending_actor_tools(
        budget, state, task=task, owner=owner, source_task_id=source_task_id,
        count=count, counter_policy=state['counter_policy'],
    )
    unpaid = count - proof['charged_tool_calls']
    if not unpaid:
        return
    cap = budget.limits['max_tool_calls']
    actor_cap = (task.get('config', {}).get('executionLimits') or {}).get('max_tool_calls')
    if (cap is not None and budget._tool_calls + unpaid > cap) or (
        actor_cap is not None and budget._control_tool_calls[task['id']] + unpaid > actor_cap
    ):
        raise ValueError('Reconciled actor tools exceed their original budget')
    budget._tool_calls += unpaid
    budget._control_tool_calls[task['id']] += unpaid
    task['_executionToolsAdmitted'] = budget._control_tool_calls[task['id']]
    budget._publish_account_frontier('tools_reconciled')


def _owner(budget: Any, task: dict[str, Any], owner: Any) -> None:
    if (
        type(owner) is not int or owner < 1 or task.get('_userId') != owner
        or task.get('_executionBudget') is not budget or budget._active.get(task.get('id')) is not task
        or not budget.authorizes_model_owner(task, owner)
    ):
        raise ValueError('Recovered actor prefix requires its exact owned account')


def restore_pending_frontier(budget: Any, task: dict[str, Any], frontier: Any, *, owner: int) -> None:
    with budget._lock:
        _owner(budget, task, owner)
        displayed, known = observed_usage_totals(task.get('usage'))
        res = _rust_bridge.call(
            'budget_validate_restore_pending_frontier',
            {
                'budget': budget._rust_state(),
                'frontier': frontier,
                'existing_frontier': budget._replayed_actor_frontier,
                'existing_replayed': budget._replayed_account,
                'task_id': task['id'],
                'owner': owner,
                'displayed': displayed,
                'known': known,
                'usage_matches_ckpt': task.get('usage') == task.get('_checkpointUsage'),
            },
            sanitize=True,
        )
        if res['already_restored']:
            return
        if not res['prefix']['already_restored']:
            budget._apply_spent_prefix(res['prefix'], res['snapshot'])
        budget._control_tool_calls[budget.root_id] -= int(res['pending_tool_sum'])
        budget._replayed_actor_frontier = res['candidate']
        budget._pending_actor_prefixes = res['pending']
        budget._rebound_actor_sources = {}


def _prepare_actor_prefix(budget: Any, task: dict[str, Any], *, source_task_id: Any, owner: int) -> Any:
    """Caller holds the account lock; validation delegates to Rust without mutating counters."""
    _owner(budget, task, owner)
    identity = task['id']
    source = budget._replayed_actor_frontier
    displayed, _ = observed_usage_totals(task.get('usage'))
    res = _rust_bridge.call(
        'budget_validate_prepare_actor_prefix',
        {
            'budget': budget._rust_state(),
            'identity': identity,
            'source_task_id': source_task_id if isinstance(source_task_id, str) else None,
            'source_actor_ids': list(source['actors']) if source is not None else [],
            'control_task_id': task.get('_executionBudgetControlTaskId', identity),
            'parent_task_id': task.get('_parentTaskId'),
            'bound_source': (budget._rebound_actor_sources or {}).get(identity),
            'pending_prefix': (budget._pending_actor_prefixes or {}).get(source_task_id) if isinstance(source_task_id, str) else None,
            'displayed': displayed,
            'tools_admitted': 1 if task.get('_executionToolsAdmitted') else 0,
            'actuals_complete': task.get('_executionActualsComplete') is not False,
        },
        sanitize=True,
    )
    return None if res['already_bound'] else res['prefix']


def _move_actor_prefix(budget: Any, task: dict[str, Any], source_task_id: str, prefix: dict[str, Any]) -> None:
    identity = task['id']
    budget._model_tokens[budget.root_id] -= prefix['tokens']
    budget._restored_descendant_tokens -= prefix['tokens']
    budget._model_tokens[identity] = prefix['tokens']
    budget._control_tool_calls[identity] = prefix['tool_calls']
    budget._actor_model_ordinals[identity] = prefix['model_ordinal']
    budget._actor_tool_ordinals[identity] = prefix['tool_ordinal']
    task['_executionToolsAdmitted'] = prefix['tool_calls']
    budget._rebound_actor_sources[identity] = source_task_id
    del budget._pending_actor_prefixes[source_task_id]


def rebind_actor_prefix(budget: Any, task: dict[str, Any], *, source_task_id: str, owner: int) -> None:
    with budget._lock:
        prefix = _prepare_actor_prefix(budget, task, source_task_id=source_task_id, owner=owner)
        if prefix is None:
            return
        if budget._actor_rebind_observer is not None:
            raise ValueError('Atomic actor recovery requires the complete actor set')
        _move_actor_prefix(budget, task, source_task_id, prefix)
        budget._publish_account_frontier(
            'actor_rebound',
            actor_rebinding={'source_task_id': source_task_id, 'target_task_id': task['id']},
        )
