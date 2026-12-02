"""Project exact aggregate actor debt from the shared account and frozen quotes (pure-Rust)."""

from lib.agent_core.account_frontier import validate_frontier
from lib.billing import _rust_bridge


def project(
    frontier,
    actor_evidence,
    *,
    owner_user_id,
    root_task_id,
    wallet_user_id,
    reserved_micro,
    model,
):
    cut = validate_frontier(frontier)
    try:
        return _rust_bridge.call(
            'bill_native_aggregate_project',
            {
                'cut': cut,
                'actor_evidence': list(actor_evidence),
                'owner_user_id': owner_user_id,
                'root_task_id': root_task_id,
                'wallet_user_id': wallet_user_id,
                'reserved_micro': reserved_micro,
                'model': model,
            },
        )
    except ValueError:
        raise
    except Exception as exc:
        raise ValueError('Aggregate actor fee evidence is invalid') from exc
