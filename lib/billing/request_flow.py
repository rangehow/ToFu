"""lib/billing/request_flow.py — Per-request reserve/settle choreography (Rust-backed)."""

from __future__ import annotations

from typing import Optional

from lib.billing import _rust_bridge
from lib.log import get_logger

logger = get_logger(__name__)


def estimate_prompt_tokens(messages: list, *, tools: list | None = None) -> int:
    return int(_rust_bridge.call('bill_request_estimate_prompt_tokens', {'messages': list(messages or ()), 'tools': tools}, sanitize=True, strict=False))


def reserve_for_task(task: dict, *, user_id: str, model: str, prompt_tokens: int, max_completion_tokens: int = 1024) -> int:
    from lib.relay_config import billing_enabled
    if not user_id or not billing_enabled():
        return 0
    from lib.billing import estimate_request_cost, reserve
    micro = estimate_request_cost(model or '', prompt_tokens=max(1, int(prompt_tokens)), max_completion_tokens=int(max_completion_tokens or 1024), headroom=1.5)
    if micro > 0:
        reserve(user_id, micro, ref_id=task['id'], note=f'reserve {model or "?"}')
        task['_billing_reservation_micro'] = micro
    task['_billingUserId'] = user_id
    return micro


def release_reservation(task: dict, *, user_id: str, reservation_micro: int, raise_on_error: bool = False) -> bool:
    if not user_id or reservation_micro <= 0:
        return True
    try:
        from lib.billing import reserve_release
        reserve_release(user_id, reservation_micro, ref_id=task['id'], note='request did not dispatch; reserve released')
        return True
    except Exception as e:
        logger.error('[Billing] reserve release failed: %s', e, exc_info=True)
        if raise_on_error:
            raise
        return False


def settle_task(task: dict, *, user_id: str, model: str, raise_on_error: bool = False) -> Optional[dict]:
    if not user_id:
        return None
    from lib.relay_config import billing_enabled
    if not billing_enabled():
        reserved = int(task.get('_billing_reservation_micro') or 0)
        if reserved > 0:
            release_reservation(task, user_id=user_id, reservation_micro=reserved, raise_on_error=raise_on_error)
        return None
    try:
        from lib.billing import InsufficientFunds, compute_request_cost, debit, settle
        if '_nativeBillingSettlement' in task:
            from lib.billing.native_settlement import decode
            cost = decode(task['_nativeBillingSettlement'], task_id=task['id'], owner_user_id=task['_userId'], wallet_user_id=user_id)
            if task.get('_billing_reservation_micro', 0) != task['_nativeBillingSettlement']['reserved_micro']:
                raise ValueError('native billing recovery request differs from frozen settlement')
            model = cost.matched_model
        elif task.get('_nativePricingRequired') is True or task.get('_nativeFrozenCostProjection') is True:
            from lib.billing.native_cost import native_task_cost
            cost = native_task_cost(task, model=model or '')
        else:
            cost = compute_request_cost(model or '', provider_id=task.get('provider_id') or None, raw_usage=task.get('usage') or {})
        snapshot = dict(cost.snapshot)
        task['_billing_cost_snapshot'] = snapshot
        note = str(_rust_bridge.call('bill_request_build_settle_note', {'model': model or '', 'snapshot': snapshot, 'total': cost.micro}, sanitize=True, strict=False))
        reserved = int(task.get('_billing_reservation_micro') or 0)
        if reserved > 0:
            snap = settle(user_id, reserved_micro=reserved, actual_micro=cost.micro, ref_id=task['id'], note=note)
            return {'cost_micro': cost.micro, 'reserved_micro': reserved, 'balance_micro': snap.balance_micro, 'matched_model': cost.matched_model, 'cost_snapshot': snapshot}
        if cost.micro > 0:
            try:
                snap = debit(user_id, cost.micro, kind='debit', ref_type='task', ref_id=task['id'], note=note, allow_negative=True)
                return {'cost_micro': cost.micro, 'balance_micro': snap.balance_micro, 'matched_model': cost.matched_model, 'cost_snapshot': snapshot}
            except InsufficientFunds as e:
                logger.warning('[Billing] debit failed: %s', e)
    except Exception as e:
        logger.error('[Billing] settle error: %s', e, exc_info=True)
        if raise_on_error:
            raise
    return None


__all__ = ['estimate_prompt_tokens', 'reserve_for_task', 'release_reservation', 'settle_task']
