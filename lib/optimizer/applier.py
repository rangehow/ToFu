"""Whitelist-gated action application and expired-action revert loop."""

from __future__ import annotations

from lib.log import audit_log, get_logger

from . import storage
from .actions import ACTION_REGISTRY, action_available_in_this_deployment

logger = get_logger(__name__)


def _rcall(op: str, payload: dict):
    from lib.knowledge._rust_bridge import call
    return call(op, payload)


def apply_proposal(proposal: dict, *, owner_user_id: int, dry_run: bool = False) -> dict:
    """Apply one validated proposal through the whitelist gate."""
    action_type = proposal['action_type']
    entry = ACTION_REGISTRY.get(action_type)
    decision = _rcall('optimizer_applier_gate_decision', {
        'proposal': proposal, 'entry_exists': entry is not None,
        'auto_apply': bool(entry and entry.get('auto_apply')),
        'action_available': bool(entry and action_available_in_this_deployment(entry)),
        'dry_run': bool(dry_run),
    })

    proposal_id = storage.create_proposal(owner_user_id=owner_user_id, **decision['create_kwargs'])
    if not decision['should_execute']:
        return {'proposal_id': proposal_id, 'action_type': action_type,
                'status': 'pending_review', 'detail': decision['status_reason']}

    try:
        apply_fn = entry['apply']
        if not callable(apply_fn):
            raise RuntimeError(f'action {action_type} has no apply handler')
        detail = apply_fn(decision['action_args'], owner_user_id=owner_user_id) or {}
    except Exception as e:
        logger.error('[Optimizer.applier] apply failed proposal=%s type=%s: %s',
                     proposal_id, action_type, e, exc_info=True)
        storage.update_proposal_status(
            proposal_id, 'rejected', reason=f'apply failed: {type(e).__name__}: {str(e)[:200]}',
            owner_user_id=owner_user_id,
        )
        audit_log('optimizer_action_failed', user_id=owner_user_id,
                  proposal_id=proposal_id, action_type=action_type, error=str(e)[:200])
        return {'proposal_id': proposal_id, 'action_type': action_type,
                'status': 'rejected', 'error': str(e)[:200]}

    storage.record_applied(
        owner_user_id=owner_user_id, proposal_id=proposal_id,
        ttl_days=decision['ttl_days'], pre_metric=decision['pre_metric'],
    )
    return {'proposal_id': proposal_id, 'action_type': action_type, 'status': 'applied', 'detail': detail}


def revert_expired_actions(*, owner_user_id: int) -> list[dict]:
    """Revert expired applied actions from ``optimizer_action_log``."""
    expired = storage.list_expired_applied_actions(owner_user_id=owner_user_id)
    if not expired:
        return []
    registry_info = {
        atype: {
            'has_revert': bool((e := ACTION_REGISTRY.get(atype)) and callable(e.get('revert'))),
            'available': bool(e and action_available_in_this_deployment(e)),
        }
        for atype in {row.get('p_action_type') or '' for row in expired}
    }
    plans = _rcall('optimizer_applier_plan_expired_reverts', {'rows': expired, 'registry_info': registry_info})

    reverts: list[dict] = []
    for p in plans:
        if p.get('bad_args_error'):
            logger.warning('[Optimizer.applier] bad action_args on %s: %s', p['log_id'], p['bad_args_error'])
        if p['mode'] == 'blocked':
            logger.warning('[Optimizer.applier] action %s unavailable; leaving %s active', p['action_type'], p['log_id'])
            reverts.append(p['descriptor'])
            continue
        if p['mode'] == 'no_handler':
            mark_reason, status_reason, desc = p['mark_reason'], p['status_reason'], p['descriptor']
        else:
            try:
                ACTION_REGISTRY[p['action_type']]['revert'](p['args'], owner_user_id=owner_user_id)
                mark_reason, status_reason, desc = p['reason'], p['reason'], p['descriptor']
            except Exception as e:
                logger.error('[Optimizer.applier] revert failed for %s: %s', p['log_id'], e, exc_info=True)
                mark_reason = f'revert errored: {type(e).__name__}: {str(e)[:120]}'
                status_reason = p['reason'] + ' (revert errored)'
                desc = {'log_id': p['log_id'], 'status': 'expired', 'error': str(e)[:200]}
        storage.mark_reverted(p['log_id'], mark_reason, owner_user_id=owner_user_id)
        storage.update_proposal_status(p['proposal_id'], 'expired', status_reason, owner_user_id=owner_user_id)
        reverts.append(desc)

    if reverts:
        logger.info('[Optimizer.applier] auto-reverted %d expired action(s)', len(reverts))
    return reverts
