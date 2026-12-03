"""Pricing — provider-scoped pricing registry and tier resolution (Rust-backed)."""

from __future__ import annotations

import threading

from lib.error_envelope import _rust_bridge as _bridge
from lib.log import get_logger
from lib.pricing import _peak, _tables
from lib.pricing._revision import RevisionedTable

logger = get_logger(__name__)
_provider_pricing_lock = threading.Lock()
_provider_init_lock = threading.Lock()


def _call(op: str, **payload):
    return _bridge.call(op, _bridge.sanitize_json(payload, nonjson_as_null=False))


def _provider_pricing() -> RevisionedTable:
    table = globals().get('PROVIDER_PRICING')
    if table is not None:
        return table
    with _provider_init_lock:
        table = globals().get('PROVIDER_PRICING')
        if table is None:
            table = RevisionedTable()
            _install_gateway_claude_cache_pricing(table)
            globals()['PROVIDER_PRICING'] = table
    return table


def __getattr__(name: str):
    if name == 'PROVIDER_PRICING':
        return _provider_pricing()
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


def __dir__() -> list[str]:
    return sorted(set(globals()) | {'PROVIDER_PRICING'})


def _claude_model_rows() -> dict:
    from lib.model_info._family import is_claude
    return {mid: row for mid, row in _tables.MODEL_PRICING.items() if is_claude(mid)}


def _gateway_claude_rows(multipliers):
    """Every Claude row with a gateway's cache multipliers; base prices unchanged."""
    return _call('pr_gateway_claude_rows', claude_rows=_claude_model_rows(), multipliers=dict(multipliers))


def _install_gateway_claude_cache_pricing(target: RevisionedTable | None = None):
    """Install declared gateway Claude cache billing per exact provider id."""
    from lib.provider.gateway_profiles import gateway_profiles
    profiles = [p for p in gateway_profiles() if (p.get('traits') or {}).get('claude_cache_multipliers')]
    if not profiles:
        return
    table = _provider_pricing() if target is None else target
    serialized = [
        {'provider_ids': list(p.get('provider_ids') or ()),
         'traits': {'claude_cache_multipliers': dict(p['traits']['claude_cache_multipliers'])}}
        for p in profiles
    ]
    updates = _call(
        'pr_gateway_claude_install_rows',
        profiles=serialized,
        claude_rows=_claude_model_rows(),
        existing_provider_ids=list(table.keys()),
    )
    if updates:
        table.update(updates)


def declared_pricing(info):
    """Convert an admitted flat per-million price without global-table lookup."""
    return _call('pr_declared_pricing', info=info)


def _legacy_context_tiers(model_id):
    """Translate the legacy QWEN_PRICING_CNY row into contextTiers."""
    qwen = _tables.QWEN_PRICING_CNY
    row = qwen.get(model_id)
    if not row and 'qwen' in (model_id or '').lower():
        row = qwen.get('_default')
    return _call('pr_legacy_context_tiers', row=row) if row else []


def normalize_pricing(model_id, info):
    """Return one canonical pricing row supporting flat or context tiers."""
    from lib.error_envelope import _rust_bridge as _bridge
    row = dict(info or {})
    tiers = row.get('contextTiers') or _legacy_context_tiers(model_id)
    if not tiers:
        return row
    payload = _bridge.sanitize_json({
        'model_id': str(model_id or ''), 'tiers': list(tiers), 'currency': row.get('currency'),
        'has_cache_write_mul': 'cacheWriteMul' in row, 'cache_write_mul': row.get('cacheWriteMul'),
        'has_cache_read_mul': 'cacheReadMul' in row, 'cache_read_mul': row.get('cacheReadMul'),
    }, nonjson_as_null=False)
    res = _bridge.call('pr_normalize_context_tiers', payload)
    for msg in res.get('warnings') or ():
        logger.debug('[Pricing] %s', msg)
    if res.get('contextTiers'):
        row['contextTiers'] = res['contextTiers']
    return row


def _choose_context_tier(tiers, prompt_tokens):
    if not tiers:
        return None
    from lib.error_envelope import _rust_bridge as _bridge
    return _bridge.call('pr_choose_context_tier', _bridge.sanitize_json(
        {'tiers': list(tiers), 'prompt_tokens': prompt_tokens}, nonjson_as_null=False))


def first_pricing_increase_boundary(model_id, provider_id=None):
    """Return the first prompt boundary followed by a dearer pricing tier."""
    pricing = lookup_pricing(model_id, provider_id, prompt_tokens=0)
    res = _call('pr_first_pricing_increase_boundary', pricing=pricing) if pricing else None
    if not res:
        return None
    res['beforeRates'] = tuple(res['beforeRates'])
    res['afterRates'] = tuple(res['afterRates'])
    return res


def build_rate_card():
    """Export the read-only rate card from the actual resolver tables."""
    return _call(
        'pr_build_rate_card',
        model_pricing=dict(_tables.MODEL_PRICING),
        qwen_pricing_cny=dict(_tables.QWEN_PRICING_CNY),
        provider_pricing=get_provider_pricing_snapshot(),
    )


def set_provider_pricing(provider_id, model_id, info):
    """Register a provider-scoped pricing override (copy-on-write)."""
    if not provider_id or not model_id:
        return
    table = _provider_pricing()
    with _provider_pricing_lock:
        current = table.get(provider_id)
        if info is None:
            if current is not None and model_id in current:
                table[provider_id] = {k: v for k, v in current.items() if k != model_id}
            return
        table[provider_id] = {**(current or {}), model_id: dict(info)}


def clear_provider_pricing(provider_id):
    """Drop all overrides for one provider."""
    table = _provider_pricing()
    with _provider_pricing_lock:
        table.pop(provider_id, None)


def lookup_pricing(model_id, provider_id=None, at=None, prompt_tokens=None):
    """Resolve pricing for a (model, provider) pair."""
    raw_row, source = None, ''
    if provider_id:
        prov = _provider_pricing().get(provider_id)
        if prov and model_id in prov:
            raw_row, source = prov[model_id], 'provider_override'
    if raw_row is None:
        row = _tables.pricing_for_model(model_id)
        if row:
            raw_row, source = row, 'model_table'
    qwen = _tables.QWEN_PRICING_CNY
    qwen_row, qwen_is_default = qwen.get(model_id), False
    if not qwen_row and 'qwen' in (model_id or '').lower():
        qwen_row, qwen_is_default = qwen.get('_default'), model_id not in qwen
    if raw_row is None and not qwen_row:
        return None
    raw_peak = raw_row.get('peak') if isinstance(raw_row, dict) else None
    resolved_at = _peak._utc_now() if at is None and isinstance(raw_peak, dict) and raw_peak.get('effective_from') else at
    res = _call(
        'pr_lookup_pricing',
        model_id=str(model_id or ''),
        raw_row=raw_row,
        source=source,
        qwen_row=qwen_row if qwen_row else None,
        qwen_is_default=qwen_is_default,
        at=resolved_at,
        prompt_tokens=prompt_tokens,
    )
    for msg in res.get('tier_warnings') or ():
        logger.debug('[Pricing] %s', msg)
    if res.get('peak_warning'):
        logger.warning('[Pricing] malformed peak block ignored (%r): %s', raw_peak, res['peak_warning'])
    pricing = res.get('pricing')
    if pricing is None:
        return None
    if isinstance(raw_peak, dict) and 'peak' in pricing:
        pricing['peak'] = dict(raw_peak)
    if res.get('peak_applied') is not None:
        logger.debug('[Pricing] peak x%s applied for %s (provider=%s)', res['peak_applied'], model_id, provider_id or '-')
    return pricing


def get_provider_pricing_snapshot():
    """Thread-safe snapshot of the full per-provider override map."""
    table = _provider_pricing()
    with _provider_pricing_lock:
        return {pid: {mid: dict(v) for mid, v in mp.items()} for pid, mp in table.items()}
