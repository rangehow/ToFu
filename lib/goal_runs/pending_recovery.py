"""Typed interrupted Goal actor evidence on the existing journal/account owners (pure-Rust checks)."""

from copy import deepcopy
from dataclasses import dataclass

from lib.billing import _rust_bridge
from lib.orchestration.execution_journal import RecoveryRefused
from lib.orchestration.invocation_frontier import preflight_registered_actor_accounts
from lib.orchestration.recovery_account import receipt_account


@dataclass(frozen=True)
class PendingGoalActors:
    source_run_id: str
    source_launch_id: str
    account_frontier: dict
    actors: dict
    positions: dict | None = None


def journal_positions(positioned, *, journal, source_cursor):
    return _rust_bridge.call(
        'goal_pending_journal_positions',
        {
            'source_cursor': source_cursor,
            'positioned': [
                [
                    seq,
                    {
                        'type': ev.get('type'),
                        'kind': ev.get('kind'),
                        'key': ev.get('key'),
                    }
                    if isinstance(ev, dict)
                    else None,
                ]
                for seq, ev in positioned
            ],
            'pending_agent_keys': list(journal.pending_agents.keys()),
            'completed_agent_keys': [
                key for key, row in journal.records.items() if row['kind'] == 'agent'
            ],
        },
        strict=False,
    )


def preflight_pending_actors(evidence, *, storage, frontier_bounds):
    metadata, journal = evidence.metadata, evidence.journal
    frontier = evidence.account_frontier
    if not journal.pending_agents or frontier is None or journal.parent_run_id:
        raise RecoveryRefused('Pending Goal actors require their complete launch and account evidence')
    if (
        not isinstance(frontier_bounds, dict)
        or set(frontier_bounds) != {
            'header_bytes', 'snapshot_bytes', 'identity_bytes', 'io_timeout_ms',
        }
    ):
        raise RecoveryRefused('Pending Goal actor inspection requires explicit native read bounds')
    receipt_accounts = [
        receipt_account(record)
        for record in journal.records.values()
        if record.get('kind') == 'agent'
    ]
    _rust_bridge.call(
        'goal_pending_validate_completed_receipts',
        {
            'owner_user_id': metadata['owner_user_id'],
            'whole': frontier['snapshot'],
            'receipt_accounts': receipt_accounts,
        },
        strict=False,
    )
    observed = preflight_registered_actor_accounts(
        storage,
        frontier,
        list(journal.pending_agents.values()),
        owner_user_id=metadata['owner_user_id'],
        conversation_id=metadata['conversation_id'],
        parent_task_id=metadata['task_id'],
        consumed_actors=evidence.consumed_actors,
        **frontier_bounds,
    )
    actors = {
        key: observed['actors'][admission['invocation_id']]
        for key, admission in journal.pending_agents.items()
    }
    return PendingGoalActors(
        metadata['run_id'],
        metadata['launch_id'],
        deepcopy(observed['account_frontier']),
        deepcopy(actors),
        deepcopy(evidence.positions),
    )
