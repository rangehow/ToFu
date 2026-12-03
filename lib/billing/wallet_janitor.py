"""lib.billing.wallet_janitor — Reclaim orphaned reservations (Rust-backed TTL resolution)."""

from __future__ import annotations

import os
import time

from lib.billing import _rust_bridge
from lib.log import audit_log, get_logger, log_context
from lib.storage import get_storage_client
from . import wallet as _wallet

logger = get_logger(__name__)
_DEFAULT_RESERVE_TTL_S = 1800


def _resolve_ttl(ttl_seconds) -> int:
    raw = os.environ.get('TOFU_BILLING_RESERVE_TTL', '') or os.environ.get('TOFU_BILLING_JANITOR_TTL', '')
    return int(_rust_bridge.call('bill_janitor_resolve_ttl', {'ttl_seconds': ttl_seconds, 'env_raw': raw})['ttl'])


def reserve_reclaim_enabled() -> bool:
    if (os.environ.get('TOFU_BILLING_JANITOR', '1') or '1').strip().lower() in {'0', 'false', 'no', 'off'}:
        return False
    from lib.auth_mode import is_multi_user
    from lib.relay_config import billing_enabled
    return is_multi_user() and billing_enabled()


def _is_task_still_running(ref_id: str, *, user_id) -> bool:
    try:
        from lib.billing.users import get_user
        from lib.tasks_pkg.manager.runtime import chat_task_runtime
        user = get_user(user_id)
        task = chat_task_runtime.get_owned(ref_id, user_id=user.owner_user_id) if user is not None else None
        return bool(task and task.get('status') in ('pending', 'running'))
    except Exception:
        return False


def find_stale_reserves(cutoff_ts: int):
    rows = get_storage_client().query('billing.reserve.stale', {'cutoff_ts': int(cutoff_ts), 'limit': 10_000}, deadline=10.0)
    return [(row['user_id'], row['ref_id'], int(row['held_micro'])) for row in rows]


def sweep_stale_reserves(ttl_seconds=None) -> dict:
    ttl = _resolve_ttl(ttl_seconds)
    summary = {'ok': True, 'reclaimed': 0, 'reclaimed_micro': 0, 'candidates': 0, 'skipped_running': 0, 'errors': 0, 'settled_native': 0, 'settled_requests': 0, 'ttl_seconds': ttl}
    with log_context('billing_reserve_sweep', logger=logger):
        try:
            stale = find_stale_reserves(int(time.time()) - ttl)
        except Exception as e:
            logger.warning('[Billing] reserve sweep query failed: %s', e)
            summary['ok'] = False
            return summary
        summary['candidates'] = len(stale)
        for user_id, ref_id, held_micro in stale:
            if _is_task_still_running(ref_id, user_id=user_id):
                summary['skipped_running'] += 1
                continue
            try:
                from lib.billing.request_settlement import recover as recover_request
                if recover_request(wallet_user_id=user_id, task_id=ref_id, held_micro=held_micro):
                    summary['settled_requests'] += 1
                    continue
                from lib.billing.native_settlement import recover
                if recover(wallet_user_id=user_id, task_id=ref_id, held_micro=held_micro):
                    summary['settled_native'] += 1
                    continue
                _wallet.reserve_release(user_id, held_micro, ref_id=ref_id, note=f'janitor: stale reserve reclaimed after {ttl}s')
                summary['reclaimed'] += 1
                summary['reclaimed_micro'] += held_micro
                audit_log('billing_reserve_reclaim', user_id=user_id, ref_id=ref_id, amount_micro=held_micro, ttl_seconds=ttl)
            except Exception as e:
                summary['errors'] += 1
                logger.error('[Billing] failed to reclaim stale reserve user=%s ref=%s: %s', user_id, ref_id, e, exc_info=True)
    return summary


__all__ = ['sweep_stale_reserves', 'find_stale_reserves', 'reserve_reclaim_enabled']
