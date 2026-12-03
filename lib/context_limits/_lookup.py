"""Read path for learned context limits with shrink TTL self-heal (pure-Rust backed)."""

import os
import time

from lib.log import audit_log, get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)

try:
    _SHRINK_TTL_DAYS = float(os.environ.get('TOFU_CTX_SHRINK_TTL_DAYS', '7') or 7)
except (TypeError, ValueError) as e:
    logger.debug('[CtxLimits] TOFU_CTX_SHRINK_TTL_DAYS parse failed, using default: %s', e)
    _SHRINK_TTL_DAYS = 7.0
_SHRINK_TTL_SEC = _SHRINK_TTL_DAYS * 86400.0


def _facade():
    import lib.context_limits as _f
    return _f


def _eval_lookup(provider_id: str | None, model: str, static_limit: int | None = None) -> dict:
    if not model:
        return {'value': None, 'resolved': static_limit}
    f = _facade()
    with f._lock:
        res = _tail_call('context_limits.lookup_eval', {
            'provider_id': provider_id, 'model': model, 'now': time.time(),
            'shrink_ttl_sec': _SHRINK_TTL_SEC, 'static_limit': static_limit,
            'learned': f._LEARNED, 'meta': f._META,
        }, sanitize=True, strict=False)
        if res.get('expired'):
            k, v = res['key'], res['expired_value']
            logger.warning('[CtxLimits] ♻️ Shrink entry expired (age %.1fd > %.1fd TTL) — dropping %s=%d',
                           res['age_sec'] / 86400.0, _SHRINK_TTL_DAYS, k, v)
            f._LEARNED.pop(k, None)
            f._META.pop(k, None)
            f._persist()
            try:
                audit_log('context_limit_learned', direction='expire', key=k, old_limit=v, age_days=res['age_days'])
            except Exception as e:
                logger.debug('[CtxLimits] audit_log expire failed: %s', e)
        return res


def lookup_learned_context_limit(provider_id: str | None, model: str) -> int | None:
    val = _eval_lookup(provider_id, model)['value']
    return None if val is None else int(val)


def resolve_learned_context_limit(provider_id: str | None, model: str, static_limit: int) -> int:
    res = _eval_lookup(provider_id, model, static_limit)['resolved']
    return static_limit if res is None else int(res)
