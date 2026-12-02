"""One accounted transfer of a whole retired actor set, through a prebound sink (Rust-backed)."""

from typing import Any

from lib.agent_core import _rust_bridge
from lib.agent_core.account_frontier import capture_frontier
from lib.agent_core.account_recovery import _move_actor_prefix, _prepare_actor_prefix


def _charge_cut(cut: Any, remaining: int) -> int:
    return int(_rust_bridge.call('frontier_charge_cut', {'cut': cut, 'remaining': remaining}))


def _prepare_bindings(budget: Any, bindings: Any, *, owner: int, expected_observer: Any) -> list[Any]:
    if (
        (expected_observer is not None and budget._actor_rebind_observer != expected_observer)
        or budget._actor_rebind_observer is None or budget._account_frontier_failed
        or budget._account_frontier_publishing or not isinstance(bindings, (list, tuple))
        or not bindings or budget._replayed_actor_frontier is None
    ):
        raise ValueError('Atomic actor recovery requires its prebound durable sink')
    prepared, identities, sources = [], set(), set()
    for row in bindings:
        if not isinstance(row, (list, tuple)) or len(row) != 2 or not isinstance(row[0], dict):
            raise ValueError('Atomic actor recovery requires task/source pairs')
        task, source = row
        prefix = _prepare_actor_prefix(budget, task, source_task_id=source, owner=owner)
        if task['id'] in identities or source in sources:
            raise ValueError('Atomic actor recovery has duplicate recipients or sources')
        identities.add(task['id'])
        sources.add(source)
        prepared.append((task, source, prefix))
    original = budget._replayed_actor_frontier
    snapshot = original['snapshot']
    expected = [k for k in original['actors'] if k != snapshot['root_task_id']]
    _rust_bridge.call(
        'budget_validate_actor_batch_set',
        {
            'budget': budget._rust_state(),
            'identities': list(identities),
            'sources': list(sources),
            'expected_sources': expected,
            'all_already_bound': all(p is None for _, _, p in prepared),
            'any_already_bound': any(p is None for _, _, p in prepared),
            'snapshot_tokens': snapshot['tokens'],
            'snapshot_tool_calls': snapshot['tool_calls'],
            'snapshot_model_ordinal': snapshot['model_ordinal'],
            'snapshot_tool_ordinal': snapshot['tool_ordinal'],
            'sum_prefix_tokens': sum(p['tokens'] for _, _, p in prepared if p is not None),
        },
    )
    return prepared


def validate_actor_recipients(budget: Any, bindings: Any, *, owner: int, expected_observer: Any) -> None:
    """Read-only complete-set admission; the transfer repeats this same check."""
    with budget._lock:
        prepared = _prepare_bindings(budget, bindings, owner=owner, expected_observer=expected_observer)
        if any(prefix is None for _, _, prefix in prepared):
            raise ValueError('Actor recipient preparation requires unused pending prefixes')


def rebind_all_actor_prefixes(budget: Any, bindings: Any, *, owner: int, expected_observer: Any = None) -> None:
    with budget._lock:
        prepared = _prepare_bindings(budget, bindings, owner=owner, expected_observer=expected_observer)
        if all(prefix is None for _, _, prefix in prepared):
            return
        cuts, remaining = [], budget._actor_rebind_bytes
        try:
            for task, source, prefix in prepared:
                _move_actor_prefix(budget, task, source, prefix)
                budget._account_frontier_version += 1
                cut = capture_frontier(
                    budget, version=budget._account_frontier_version, reason='actor_rebound',
                    actor_rebinding={'source_task_id': source, 'target_task_id': task['id']},
                )
                remaining = _charge_cut(cut, remaining)
                cuts.append(cut)
            budget._account_frontier_publishing = True
            budget._actor_rebind_observer(tuple(cuts))
        except BaseException:
            budget._account_frontier_failed = True
            budget._mark_observation_incomplete()
            raise
        finally:
            budget._account_frontier_publishing = False
