"""Read-current bearer validation with Rust-backed audit-touch scheduling."""

from __future__ import annotations

import os
import time
from typing import Optional

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call
from lib.storage import StorageError, get_storage_client
from lib.storage.deadline_policy import storage_write_deadline
from lib.storage.retry import decline_storage_wait, storage_wait_owner

from ._context import AuthContext

logger = get_logger(__name__)
_TOUCH_CACHE_MAX = 2048


def _touch_interval_seconds() -> float:
    return float(_tail_call('api_keys.touch_interval', {'raw': os.environ.get('TOFU_CREDENTIAL_TOUCH_INTERVAL_S', '').strip()})['interval_s'])


_TOUCH_INTERVAL_S = _touch_interval_seconds()
_TOUCH_RETRY_S = min(10.0, _TOUCH_INTERVAL_S)


def _reserve_audit_touch(row: dict, now: float, monotonic_now: float) -> tuple[bool, float]:
    res = _tail_call('api_keys.touch_reserve', {
        'credential_id': str(row['id']), 'last_used_at': row.get('last_used_at'),
        'now': float(now), 'monotonic_now': float(monotonic_now),
        'interval_s': float(_TOUCH_INTERVAL_S), 'cache_max': _TOUCH_CACHE_MAX,
    }, sanitize=True, strict=False)
    return bool(res['should_touch']), float(res['touch_if_before'])


def _defer_failed_audit_touch(credential_id: str, monotonic_now: float) -> None:
    if _tail_call('api_keys.touch_defer', {'credential_id': credential_id, 'monotonic_now': float(monotonic_now), 'retry_s': float(_TOUCH_RETRY_S)}).get('should_warn'):
        logger.warning('[ApiKeys] credential last-used audit touch deferred; request authority was already validated read-only')


def _touch_audit_metadata(row: dict, now: float, monotonic_now: float) -> None:
    should_touch, touch_if_before = _reserve_audit_touch(row, now, monotonic_now)
    if not should_touch:
        return
    credential_id = str(row['id'])
    try:
        with storage_wait_owner(decline_storage_wait):
            get_storage_client(write=True).command(
                'credential.touch', {
                    'credential_id': credential_id, 'owner_user_id': int(row['owner_user_id']),
                    'tenant_id': str(row['tenant_id'] or ''), 'used_at': now, 'touch_if_before': touch_if_before,
                }, None, priority='maintenance', deadline=storage_write_deadline('credential.touch'))
    except (StorageError, RuntimeError):
        _defer_failed_audit_touch(credential_id, monotonic_now)


def _reset_touch_budget_for_test() -> None:
    _tail_call('api_keys.touch_reset', {})


def validate_token(token: str) -> Optional[AuthContext]:
    prep = _tail_call('api_keys.prepare_token_lookup', {'token': token}, sanitize=True, strict=False)
    if not prep['valid_shape']:
        return None
    now = time.time()
    row = get_storage_client().query('credential.validate', {'secret_hash': prep['secret_hash'], 'now': now})
    if row is None:
        return None
    _touch_audit_metadata(row, now, time.monotonic())
    return AuthContext(
        key_id=row['id'], name=row['name'], scopes=frozenset(row['scopes']),
        rate_limit_rpm=int(row['rate_limit_rpm']), rate_limit_tpd=int(row['rate_limit_tpd']),
        owner_user_id=int(row['owner_user_id']), account_user_id=str(row['account_user_id'] or ''),
        tenant_id=str(row['tenant_id'] or '') or None)


def identify_known_token(token: str) -> Optional[dict]:
    prep = _tail_call('api_keys.prepare_token_lookup', {'token': token}, sanitize=True, strict=False)
    if not prep['valid_shape']:
        return None
    return get_storage_client().query('credential.identify', {'secret_hash': prep['secret_hash']})


__all__ = ['identify_known_token', 'validate_token']
