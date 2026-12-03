"""Owner-scoped model-routing projection for model profiles (pure-Rust backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.model_info.capability_taxonomy import is_chat_model
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)


def _routing_model_entries(*, owner_user_id: int, tenant_id: str | None, repository=None) -> list[tuple[str, dict]]:
    try:
        from lib.model_routing import ModelRoutingRepository, OwnerBoundary
        authority = (repository or ModelRoutingRepository()).get(OwnerBoundary.create(owner_user_id, tenant_id))
    except Exception as exc:
        logger.warning('[ModelProfile] owner routing load failed: %s', exc)
        return []
    if authority.revision <= 0:
        return []
    document = authority.document
    models_by_key = {(row['creator_id'], row['model_id']): row for row in document['models']}
    from lib.model_catalog.aa import cached_routing_scores
    rows = _tail_call('model_profiles.project_routing_document', {
        'document': document, 'aa_scores': cached_routing_scores(list(models_by_key.values())),
        'owner_user_id': owner_user_id, 'tenant_id': tenant_id, 'revision': authority.revision,
    }, sanitize=True, strict=False)
    return [(str(pid), dict(entry)) for pid, entry in rows]


def _lookup_pricing_info(model_id: str, provider_id: str, entry: dict) -> dict | None:
    if isinstance(entry.get('pricing'), dict):
        return dict(entry['pricing'])
    try:
        from lib.pricing import lookup_pricing
        try:
            info = lookup_pricing(model_id, provider_id, prompt_tokens=0)
        except TypeError as exc:
            logger.debug('[ModelProfile] legacy pricing signature for %s/%s: %s', provider_id, model_id, exc)
            info = lookup_pricing(model_id, provider_id)
        return dict(info) if isinstance(info, dict) else None
    except Exception as exc:
        logger.debug('[ModelProfile] price lookup failed for %s/%s: %s', provider_id, model_id, exc)
        return None


def _needs_cny(info: dict | None) -> bool:
    if not info:
        return False
    sel = info.get('selectedTier')
    curr = (sel.get('currency') if isinstance(sel, dict) else None) or info.get('currency') or 'USD'
    return str(curr).upper() == 'CNY'


def _price_snapshot(model_id: str, provider_id: str, model_entry: dict) -> dict:
    info = _lookup_pricing_info(model_id, provider_id, model_entry)
    rate = None
    if _needs_cny(info):
        from lib.pricing import DEFAULT_USD_CNY_RATE
        rate = DEFAULT_USD_CNY_RATE
    return dict(_tail_call('model_profiles.price_snapshot', {
        'info': info, 'fallback_cost': model_entry.get('cost'), 'usd_cny_rate': rate,
    }, sanitize=True, strict=False))


def configured_model_profiles(
    *, providers: list | None = None, provider_id: str = '',
    owner_user_id: int | None = None, tenant_id: str | None = None, repository=None,
) -> list[dict]:
    entries: list[tuple[str, dict]] = []
    if providers is not None:
        raw = _tail_call('model_profiles.extract_provider_entries', {'providers': providers, 'provider_id': provider_id}, sanitize=True, strict=False)
        entries = [(str(pid), dict(entry)) for pid, entry in raw]
    elif owner_user_id is not None:
        entries = [(p, e) for p, e in _routing_model_entries(owner_user_id=owner_user_id, tenant_id=tenant_id, repository=repository) if not provider_id or p == provider_id]

    items, needs_cny = [], False
    for pid, entry in entries:
        model_id = str(entry.get('model_id') or '').strip()
        caps = {str(x) for x in (entry.get('capabilities') or ()) if x}
        if not model_id or 'text' not in caps or not is_chat_model(caps):
            continue
        pricing_info = _lookup_pricing_info(model_id, pid, entry)
        needs_cny = needs_cny or _needs_cny(pricing_info)
        items.append({'provider_id': pid, 'entry': entry, 'pricing_info': pricing_info})

    usd_cny_rate = None
    if needs_cny:
        from lib.pricing import DEFAULT_USD_CNY_RATE
        usd_cny_rate = DEFAULT_USD_CNY_RATE

    res = _tail_call('model_profiles.build_catalog_profiles', {'items': items, 'usd_cny_rate': usd_cny_rate}, sanitize=True, strict=False)
    for warn in res.get('warnings') or ():
        logger.warning('[ModelProfile] invalid explicit quality=%r for %s', warn.get('quality'), warn.get('model_id'))
    return list(res['profiles'])


__all__ = ['configured_model_profiles']
