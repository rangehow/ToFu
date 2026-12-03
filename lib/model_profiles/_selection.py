"""Conservative role/tier selection over configured model profiles (pure-Rust backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.model_profiles._catalog import configured_model_profiles
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)


def select_model_for_tier(
    tier: str, *, parent_model: str = '', role: str = '', provider_id: str = '',
    providers: list | None = None, owner_user_id: int | None = None,
    tenant_id: str | None = None, repository=None,
) -> str:
    pre = _tail_call('model_profiles.select_for_tier', {
        'tier': tier or '', 'parent_model': parent_model or '', 'role': role or '', 'preflight': True,
    })
    if pre['reason'] != 'need_profiles':
        if pre['reason'] == 'inherit_parent':
            logger.debug('[ModelProfile] tier=%s role=%s inheriting parent=%s', tier, role or '-', parent_model)
        return str(pre['resolved'])

    profiles = configured_model_profiles(
        providers=providers, provider_id=provider_id, owner_user_id=owner_user_id,
        tenant_id=tenant_id, repository=repository)
    res = _tail_call('model_profiles.select_for_tier', {
        'tier': tier, 'parent_model': parent_model or '', 'role': role or '', 'profiles': profiles,
    }, sanitize=True, strict=False)
    chosen = res.get('chosen')
    if not chosen:
        logger.debug('[ModelProfile] no proven candidate tier=%s role=%s provider=%s; keeping parent=%s',
                     tier, role or '-', provider_id or '-', parent_model or '-')
        return str(res['resolved'])
    resolved = str(res['resolved'])
    logger.info('[ModelProfile] tier=%s role=%s parent=%s provider=%s -> %s (quality=%s evidence=%s confidence=%.2f price=%s)',
                tier, role or '-', parent_model or '-', provider_id or '-', resolved, chosen.get('quality'),
                chosen.get('evidence'), float(chosen.get('confidence') or 0), (chosen.get('price') or {}).get('blendedUsdPerMTok'))
    return resolved


__all__ = ['select_model_for_tier']
