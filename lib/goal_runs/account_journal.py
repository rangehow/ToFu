"""Goal composition for the shared budget's whole-account durable observations (pure-Rust checks)."""

from copy import deepcopy

from lib.agent_core.account_frontier import (
    FORMAT,
    validate_frontier,
    validate_recovery_transition,
)
from lib.agent_core.budget_snapshot import validate_snapshot
from lib.billing import _rust_bridge
from lib.orchestration.execution_journal import RecoveryRefused

EVENT = 'execution_account_frontier'


def install_account_journal(task, journal, metadata, *, native_handoff=None):
    from lib.agent_core.execution_budget import _ensure_execution_budget
    budget = _ensure_execution_budget(task)

    def observe(frontier):
        if (
            task.get('id') != metadata['task_id']
            or task.get('_userId') != metadata['owner_user_id']
            or frontier['snapshot']['root_task_id'] != metadata['task_id']
            or frontier['snapshot']['owner_user_id'] != metadata['owner_user_id']
        ):
            raise RecoveryRefused('Goal account observation binding changed')
        journal.publish_account_frontier(frontier, launch_id=metadata['launch_id'])

    options = {}
    if native_handoff is not None:
        if (
            native_handoff.task is not task
            or native_handoff.budget is not budget
            or native_handoff.journal is not journal
        ):
            raise RecoveryRefused('Goal native handoff belongs to another journal or task')
        options = {
            'actor_rebind_observer': native_handoff.commit_frontiers,
            'actor_rebind_bytes': native_handoff.evidence_bytes,
        }
    budget.bind_account_frontier_observer(observe, **options)


def read_account_frontier(events, metadata):
    events = list(events)
    observed = [event for event in events if event.get('type') == EVENT]
    if metadata.get('account_frontier_format') != FORMAT:
        if observed:
            raise RecoveryRefused('Goal account observations have no launch binding')
        return None
    validated_frontiers = []
    validated_seed = None
    try:
        if observed and 'account_seed' in metadata:
            validated_seed = validate_snapshot(metadata['account_seed'])
        previous = None
        for event in observed:
            current = validate_frontier(event['frontier'])
            if previous is not None:
                validate_recovery_transition(previous, current)
            validated_frontiers.append(current)
            previous = current
    except (KeyError, TypeError, ValueError) as exc:
        raise RecoveryRefused('Goal account observations could not be verified') from exc
    res = _rust_bridge.call(
        'goal_account_journal_validate_sequence',
        {
            'events': [
                {'type': e.get('type'), 'launch_id': e.get('launch_id')}
                for e in events
            ],
            'metadata': {
                'account_frontier_format': metadata.get('account_frontier_format'),
                'launch_id': metadata.get('launch_id'),
                'owner_user_id': metadata.get('owner_user_id'),
                'task_id': metadata.get('task_id'),
            },
            'validated_frontiers': validated_frontiers,
            'validated_seed': validated_seed,
        },
        strict=False,
    )
    return deepcopy(res['frontier'])


def recovery_account_snapshot(events, metadata):
    return settled_account_snapshot(read_account_frontier(events, metadata), metadata)


def settled_account_snapshot(frontier, metadata):
    candidate = frontier['snapshot'] if frontier is not None else metadata.get('account_seed')
    if candidate is None:
        return None
    try:
        snapshot = validate_snapshot(candidate)
    except ValueError as exc:
        raise RecoveryRefused('Goal account is not a complete settled frontier') from exc
    _rust_bridge.call(
        'goal_account_journal_validate_settled',
        {'snapshot': snapshot, 'owner_user_id': metadata['owner_user_id']},
    )
    return snapshot
