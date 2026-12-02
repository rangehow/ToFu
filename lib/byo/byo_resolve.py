"""Retired v1 BYO resolver retained as a migration compatibility shim (pure-Rust backed)."""

from __future__ import annotations

import time
from typing import TYPE_CHECKING

from lib.byo.byo_providers import resolve_model_string, sanitise_extra_headers, touch_provider
from lib.log import get_logger, task_log_tag
from lib.server_boot._tail_bridge import call as _tail_call

if TYPE_CHECKING:
    from lib.llm_dispatch.ephemeral import EphemeralSlotHandle

logger = get_logger(__name__)


def dispose_ephemeral_slot(handle) -> bool:
    from lib.llm_dispatch.ephemeral import dispose_ephemeral_slot as implementation
    return implementation(handle)


def resolve_model_and_provider(
    model_str: str, provider_block: dict | None, owner_user_id: int, *, tenant_id: str | None = None,
) -> tuple[str, EphemeralSlotHandle | None, dict | None, str | None, int | None]:
    plan = _tail_call('byo.plan_resolve', {'model_str': model_str, 'provider_block': provider_block}, sanitize=True, strict=False)
    if plan['action'] == 'error':
        return '', None, None, str(plan['error']), int(plan['status'])

    if plan['action'] == 'inline':
        headers, hdr_err = sanitise_extra_headers(plan.get('extra_headers') or {})
        if hdr_err:
            return '', None, None, hdr_err, 400
        try:
            from lib.llm_dispatch.ephemeral import mint_ephemeral_slot
            handle = mint_ephemeral_slot(
                base_url=str(plan['url']), api_key=str(plan['api_key']), model_id=str(plan['model_id']),
                owner=f'owner:{owner_user_id}', extra_headers=headers, thinking_format=str(plan['thinking_format']))
        except (ValueError, RuntimeError) as e:
            logger.warning('[byo_resolve] inline-provider mint failed url=%s: %s', plan['url'], e)
            return '', None, None, str(e), 400
        return str(plan['model_id']), handle, None, None, None

    rm = resolve_model_string(str(plan['model_str']), owner_user_id, tenant_id=tenant_id)
    if rm is None:
        return '', None, None, f'model string {model_str!r} references an unknown or disabled BYO provider; check the @prov_xxx suffix', 404
    if rm.provider is None:
        return rm.model_id, None, None, None, None
    prov = rm.provider
    try:
        from lib.llm_dispatch.ephemeral import mint_ephemeral_slot
        handle = mint_ephemeral_slot(
            base_url=prov['base_url'], api_key=prov.get('api_key') or '', model_id=rm.model_id,
            owner=f'owner:{owner_user_id}:{prov["id"]}', extra_headers=prov.get('extra_headers') or {},
            thinking_format=prov.get('thinking_format') or '')
    except (ValueError, RuntimeError) as e:
        logger.warning('[byo_resolve] BYO provider mint failed prov=%s: %s', prov.get('id'), e)
        return '', None, None, str(e), 400
    touch_provider(prov['id'], owner_user_id, tenant_id=tenant_id)
    return rm.model_id, handle, prov, None, None


def dispose_after_terminal(task: dict, handle: EphemeralSlotHandle) -> None:
    deadline = time.time() + 3600
    while task.get('status') not in ('done', 'error', 'aborted'):
        if time.time() >= deadline:
            logger.warning('[byo_resolve] ephemeral handle %s: task %s still running after 1h, force-disposing',
                           handle.handle_id, task_log_tag(task.get('id', '?')))
            break
        time.sleep(0.5)
    dispose_ephemeral_slot(handle)


__all__ = ['resolve_model_and_provider', 'dispose_after_terminal', 'dispose_ephemeral_slot']
