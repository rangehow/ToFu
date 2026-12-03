"""Write path: shrink / expand learning + anti-blip strike gate (pure-Rust backed)."""

import time

from lib.log import audit_log, get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)

_EXPAND_HEADROOM = 0.05
_MIN_SHRINK_FACTOR = 0.10
_BIG_DROP_FACTOR = 0.5
_REQUIRED_STRIKES = 2
_STRIKE_WINDOW_SEC = 3600.0


def _facade():
    import lib.context_limits as _f
    return _f


def _register_strike(k: str, candidate: int, now: float) -> int:
    f = _facade()
    res = _tail_call('context_limits.register_strike', {
        'meta': f._META.get(k), 'has_learned': k in f._LEARNED, 'candidate': int(candidate), 'now': float(now),
    }, sanitize=True, strict=False)
    f._META[k] = res['meta']
    return int(res['strikes'])


def _clear_pending_strikes(k: str) -> bool:
    f = _facade()
    res = _tail_call('context_limits.clear_pending_strikes', {'meta': f._META.get(k)}, sanitize=True, strict=False)
    if not res['changed']:
        return False
    f._META.pop(k, None) if res['delete'] else f._META.__setitem__(k, res['meta'])
    return True


def _emit_audit(**kwargs) -> None:
    try:
        audit_log('context_limit_learned', **kwargs)
    except Exception as e:
        logger.debug('[CtxLimits] audit_log failed: %s', e)


def learn_shrink_from_error(
    provider_id: str | None, model: str, reported_tokens: int | None,
    preset_limit: int | None = None, stated_max: int | None = None,
) -> dict | None:
    f = _facade()
    with f._lock:
        plan = _tail_call('context_limits.plan_shrink', {
            'provider_id': provider_id, 'model': model, 'reported_tokens': reported_tokens,
            'preset_limit': preset_limit, 'stated_max': stated_max, 'now': time.time(),
            'learned': f._LEARNED, 'meta': f._META,
        }, sanitize=True, strict=False)
        action = plan['action']
        if action == 'noop':
            return None
        k = plan['key']
        if action == 'clear_pending':
            f._META.pop(k, None) if plan['delete_meta'] else f._META.__setitem__(k, plan['new_meta'])
            f._persist()
            return None
        if action == 'hold_strike':
            f._META[k] = plan['new_meta']
            logger.warning('[CtxLimits] ⏳ Big inferred shrink for provider=%s model=%s (%s → %d) held: strike %d/%d',
                           provider_id or '?', model, plan['prior_known'], plan['candidate'], plan['strikes'], _REQUIRED_STRIKES)
            f._persist()
            return None
        f._LEARNED[k] = int(plan['new_limit'])
        f._META[k] = plan['new_meta']
        f._persist()

    candidate, old = int(plan['new_limit']), plan['old_limit']
    logger.warning('[CtxLimits] ⚙️ Learned SHRUNK context limit for provider=%s model=%s: %d (was %s)',
                   provider_id or '?', model, candidate, old if old is not None else (preset_limit or 'unknown'))
    _emit_audit(direction='shrink', provider_id=provider_id or '', model=model, new_limit=candidate,
                old_limit=old, reported_tokens=reported_tokens, stated_max=stated_max,
                authoritative=bool(plan['authoritative']))
    return plan['result']


def learn_expand_from_success(
    provider_id: str | None, model: str, observed_tokens: int, preset_limit: int | None = None,
) -> dict | None:
    f = _facade()
    with f._lock:
        plan = _tail_call('context_limits.plan_expand', {
            'provider_id': provider_id, 'model': model, 'observed_tokens': observed_tokens,
            'preset_limit': preset_limit, 'now': time.time(), 'learned': f._LEARNED,
        }, sanitize=True, strict=False)
        if plan['action'] != 'persist':
            return None
        k = plan['key']
        f._LEARNED[k] = int(plan['new_limit'])
        f._META[k] = plan['new_meta']
        f._persist()

    candidate, old = int(plan['new_limit']), plan['old_limit']
    logger.warning('[CtxLimits] ⚙️ Learned EXPANDED context limit for provider=%s model=%s: %d (was %s, observed=%d)',
                   provider_id or '?', model, candidate, old if old is not None else (preset_limit or 'unknown'), observed_tokens)
    _emit_audit(direction='expand', provider_id=provider_id or '', model=model, new_limit=candidate,
                old_limit=old, observed_tokens=observed_tokens)
    return plan['result']
