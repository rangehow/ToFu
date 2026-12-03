"""Restore shared admission from validated Flow receipts before new effects (Rust-backed)."""

from lib.agent_core.budget_snapshot import validate_snapshot
from lib.orchestration._rust_bridge import call as _rust_call

FIELD = 'execution_account'


def receipt_account(record):
    from lib.orchestration.execution_journal import RecoveryRefused
    if FIELD not in record:
        if 'account_root_task_id' in (record.get('invocation_completion') or {}):
            raise RecoveryRefused('Invocation completion is missing its execution account')
        return None
    try:
        snapshot = validate_snapshot(record[FIELD])
        _rust_call('recovery.validate_receipt_account_match', {'record': record, 'snapshot': snapshot})
        return snapshot
    except (KeyError, TypeError, ValueError) as exc:
        raise RecoveryRefused('Invalid execution account receipt') from exc


def prepare_recovery_account(task, records, *, snapshot=None):
    from lib.agent_core.execution_budget import _ensure_execution_budget
    from lib.orchestration.execution_journal import RecoveryRefused
    budget = _ensure_execution_budget(task)
    snapshots, missing, whole_snapshot = [], False, None
    if snapshot is not None:
        try:
            snapshot = validate_snapshot(snapshot)
            if (snapshot['owner_user_id'] != task['_userId'] or snapshot['limits'] != budget.limits
                    or not all(snapshot[k] for k in ('complete', 'settled', 'usage_known'))):
                raise ValueError('whole-account authority changed')
        except ValueError as exc:
            raise RecoveryRefused('Recovered whole-account evidence is invalid') from exc
        snapshots.append(snapshot)
        whole_snapshot = snapshot
    for record in records.values():
        if record.get('kind') != 'agent':
            continue
        snap = receipt_account(record)
        if snap is None:
            missing = True
        else:
            if snap['owner_user_id'] != task['_userId'] or snap['limits'] != budget.limits:
                raise RecoveryRefused('Recovered execution account owner or limits changed')
            if not snap['usage_known']:
                raise RecoveryRefused('Flow recovery contains unknown execution consumption')
            snapshots.append(snap)
    bounded = any(budget.limits[k] is not None for k in ('max_tokens', 'max_tool_calls'))
    selected_idx = _rust_call('journal.select_recovery_account_frontier', {
        'snapshots': snapshots, 'whole_index': 0 if whole_snapshot is not None else None,
        'has_missing': missing, 'bounded': bounded,
    })
    if selected_idx is None:
        return lambda: None
    selected = snapshots[selected_idx]

    def restore():
        try:
            budget.restore_replay_snapshot(task, selected, owner=task['_userId'])
        except ValueError as exc:
            raise RecoveryRefused('Flow execution account could not be restored') from exc
    return restore
