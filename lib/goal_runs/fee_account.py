"""Freeze trusted launch fee authority (pure-Rust validation)."""

from lib.billing import _rust_bridge
from lib.orchestration.execution_journal import RecoveryRefused


def from_task(task):
    try:
        return _rust_bridge.call(
            'goal_fee_account_from_task',
            {
                'wallet': task.get('_billingUserId'),
                'held': task.get('_billing_reservation_micro', 0),
            },
        )
    except RecoveryRefused:
        raise
    except Exception as exc:
        raise RecoveryRefused('Goal launch has an invalid fee reservation') from exc


def original_reservation(task, metadata, *, storage, deadline):
    target = from_task(task)
    pre = _rust_bridge.call(
        'goal_fee_account_validate_reservation',
        {'phase': 'pre', 'target': target, 'metadata': metadata},
        sanitize=True,
        strict=False,
    )
    if pre['mode'] == 'cost':
        return None, 0
    wallet = pre['wallet']
    reservation = storage.query(
        'billing.ledger.find',
        {'user_id': wallet, 'kind': 'reserve', 'ref_type': 'reserve', 'ref_id': pre['task_id']},
        deadline=deadline,
    )
    res = _rust_bridge.call(
        'goal_fee_account_validate_reservation',
        {
            'phase': 'verify',
            'target': target,
            'metadata': metadata,
            'reservation': reservation,
        },
        sanitize=True,
        strict=False,
    )
    return res['wallet'], int(res['held'])
