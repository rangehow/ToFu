"""lib/llm_dispatch/ephemeral.py — Ephemeral, request-scoped Slot injection (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass
import os
import secrets
import socket
import threading
import time
from typing import Optional

from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import audit_log, get_logger

from .config import DEFAULT_SLOT_CONFIGS
from .slot import Slot

logger = get_logger(__name__)

__all__ = [
    'EphemeralSlotHandle',
    'prepare_ephemeral_slot',
    'publish_ephemeral_slots',
    'mint_ephemeral_slot',
    'dispose_ephemeral_slots',
    'dispose_ephemeral_slot',
    'count_ephemeral_slots',
]


def _benchmark_mode() -> bool:
    return os.environ.get('TOFU_DISABLE_CONFIGURED_SLOTS', '').strip().lower() \
        in ('1', 'true', 'yes', 'on')


def _preflight_enabled() -> bool:
    raw = os.environ.get('TOFU_EPHEMERAL_PREFLIGHT', '').strip().lower()
    if raw != '':
        return raw not in ('0', 'false', 'no', 'off')
    return not _benchmark_mode()


def _preflight_timeout() -> float:
    try:
        t = float(os.environ.get('TOFU_EPHEMERAL_PREFLIGHT_TIMEOUT', '3'))
        return t if t > 0 else 3.0
    except (ValueError, TypeError) as e:
        logger.debug('[Ephemeral] TOFU_EPHEMERAL_PREFLIGHT_TIMEOUT parse failed: %s', e)
        return 3.0


def _probe_reachable(base_url: str) -> tuple[bool, str]:
    ep = _bridge.call('url_network_endpoint', {'url': str(base_url or '')})
    if not ep or not ep[0]:
        return False, 'no host in url'
    host = str(ep[0])
    port = int(ep[1]) if ep[1] is not None else (443 if str(base_url).lower().startswith('https://') else 80)
    try:
        with socket.create_connection((host, port), timeout=_preflight_timeout()):
            return True, 'ok'
    except (OSError, socket.timeout) as e:
        logger.debug('[Ephemeral] reachability probe connect failed: %s', e)
        return False, '%s: %s' % (type(e).__name__, e)


def _audit_slot(event: str, **details) -> None:
    try:
        audit_log(event, **details)
    except Exception as exc:
        logger.warning('[Ephemeral] audit event=%s failed (%s)', event, type(exc).__name__)


_lock = threading.Lock()
_handles: dict[str, 'EphemeralSlotHandle'] = {}


@dataclass
class EphemeralSlotHandle:
    handle_id: str
    slot: Slot
    owner: str
    minted_at: float
    disposed: bool = False
    proxy_bypass_host: str = ''


def _normalise_base_url(url: str) -> str:
    if not isinstance(url, str):
        raise ValueError('base_url must be a string')
    url = str(_bridge.call('url_normalise_ephemeral_syntax', {'url': url}))
    from lib.byo.byo_egress import EgressDenied, validate_egress_url
    try:
        validate_egress_url(url)
    except EgressDenied as e:
        raise ValueError(str(e)) from e
    return url


def _release_proxy_bypass(handle: EphemeralSlotHandle) -> None:
    host, handle.proxy_bypass_host = handle.proxy_bypass_host, ''
    if host:
        from lib.proxy import release_no_proxy_host
        release_no_proxy_host(host)


def _seed_caps_and_pricing(model_id: str) -> tuple[set, float, float, float]:
    extra = None
    override = DEFAULT_SLOT_CONFIGS.get(model_id)
    if isinstance(override, dict):
        extra = {model_id: {**override, 'caps': sorted(override.get('caps') or ())}}
    res = _bridge.call('policy_seed_ephemeral_defaults', {
        'model_id': str(model_id or ''),
        'extra_configs': extra,
    })
    return set(res['capabilities']), float(res['rpm']), float(res['latency']), float(res['cost'])


@dataclass(frozen=True)
class _EndpointVerdict:
    base_url: str
    self_hosted: bool


def _check_endpoint(base_url) -> _EndpointVerdict:
    base_url = _normalise_base_url(base_url)
    self_hosted = False
    try:
        from lib.llm_dispatch.discovery import should_bypass_proxy
        self_hosted = should_bypass_proxy(base_url)
    except Exception as e:
        logger.debug('[Ephemeral] self-hosted classification failed: %s', e)

    if self_hosted and _preflight_enabled():
        ok, detail = _probe_reachable(base_url)
        if not ok:
            logger.warning('[Ephemeral] pre-flight probe FAILED for %s: %s', base_url, detail)
            raise ValueError(
                'endpoint unreachable at %s (%s); the model server may be '
                'down or the port not listening' % (base_url, detail))
        logger.debug('[Ephemeral] pre-flight probe ok for %s', base_url)
    elif self_hosted and _benchmark_mode():
        logger.debug('[Ephemeral] pre-flight probe skipped for %s '
                     '(benchmark mode: TOFU_DISABLE_CONFIGURED_SLOTS)', base_url)
    return _EndpointVerdict(base_url, self_hosted)


def _endpoint_verdict(base_url, endpoint_verdicts) -> _EndpointVerdict:
    if endpoint_verdicts is None:
        return _check_endpoint(base_url)
    verdict = endpoint_verdicts.get(base_url)
    if verdict is None:
        try:
            verdict = _check_endpoint(base_url)
        except ValueError as exc:
            verdict = exc
        endpoint_verdicts[base_url] = verdict
    if isinstance(verdict, ValueError):
        raise ValueError(*verdict.args)
    return verdict


def prepare_ephemeral_slot(*, base_url: str, api_key: str, model_id: str,
                           owner: str = '',
                           extra_headers: Optional[dict] = None,
                           thinking_format: str = '',
                           inference_profile: Optional[dict] = None,
                           context_window: int = 0,
                           capabilities: Optional[set] = None,
                           wire_model_id: str = '',
                           protocol: str = '',
                           responses_profile: str = '',
                           oauth: str = '',
                           adapter: Optional[dict] = None,
                           routing_owner_user_id: int = 0,
                           routing_tenant_id: str = '',
                           provider_pin_id: str = '',
                           endpoint_verdicts: Optional[dict] = None,
                           ) -> EphemeralSlotHandle:
    endpoint = _endpoint_verdict(base_url, endpoint_verdicts)
    base_url = endpoint.base_url
    if not isinstance(model_id, str) or not model_id.strip():
        raise ValueError('model_id is required')
    model_id = model_id.strip()
    wire_model_id = str(wire_model_id or model_id).strip()
    if not wire_model_id:
        raise ValueError('wire_model_id is required')
    api_key = (api_key or '').strip()

    caps, rpm, latency, cost = _seed_caps_and_pricing(model_id)
    if capabilities is not None:
        caps = set(capabilities)

    handle_id = secrets.token_hex(8)
    slot = Slot(
        key_name=f'ephemeral_{handle_id}',
        api_key=api_key,
        model=wire_model_id,
        logical_model=model_id,
        capabilities=caps,
        base_url=base_url,
        provider_id=(provider_pin_id or (
            f'ephemeral:{owner}:{handle_id}' if owner else f'ephemeral:{handle_id}')),
        routing_owner_user_id=int(routing_owner_user_id or 0),
        routing_tenant_id=str(routing_tenant_id or ''),
        request_scoped=True,
        extra_headers=dict(extra_headers or {}),
        thinking_format=thinking_format or '',
        inference_profile=inference_profile or {'reasoning': {'support': 'unknown'}},
        context_window=context_window,
        protocol=protocol,
        responses_profile=responses_profile or '',
        oauth=oauth or '',
        adapter=dict(adapter or {}),
        rpm_limit=rpm,
        latency_ema=latency,
        cost_per_1k_tokens=cost,
        stream_only=False,
    )
    handle = EphemeralSlotHandle(
        handle_id=handle_id, slot=slot, owner=str(owner or ''), minted_at=time.time(),
    )
    if endpoint.self_hosted:
        from lib.proxy import lease_no_proxy_url
        handle.proxy_bypass_host = lease_no_proxy_url(base_url)
    return handle


def _route_groups(handles) -> dict[tuple[str, str], list[EphemeralSlotHandle]]:
    groups: dict[tuple[str, str], list[EphemeralSlotHandle]] = {}
    for handle in handles:
        groups.setdefault((handle.owner, handle.slot.provider_id), []).append(handle)
    return groups


def publish_ephemeral_slots(handles) -> None:
    handles = list(handles)
    if not handles:
        return
    from lib.resource_control.adapters import bind_ephemeral
    bind_ephemeral()
    from .factory import get_dispatcher

    dispatcher = get_dispatcher()
    slots = [handle.slot for handle in handles]
    try:
        with _lock, dispatcher._lock:
            registered = []
            try:
                for handle in handles:
                    _handles[handle.handle_id] = handle
                    registered.append(handle)
                dispatcher.slots.publish(slots)
            except BaseException:
                for handle in registered:
                    _handles.pop(handle.handle_id, None)
                dispatcher.slots.withdraw(slots)
                raise
    except BaseException:
        for handle in handles:
            handle.disposed = True
            _release_proxy_bypass(handle)
        raise

    try:
        for (owner, provider_id), group in _route_groups(handles).items():
            primary = group[0].slot
            api_key_hint = '<configured>' if primary.api_key else '<empty>'
            _audit_slot('ephemeral_slot_mint', handle=group[0].handle_id,
                        owner=owner, provider_id=provider_id, slots=len(group),
                        model=primary.model, base_url=primary.base_url,
                        api_key_hint=api_key_hint)
            logger.info('[Ephemeral] mint provider=%s owner=%s slots=%d primary=%s url=%s key=%s',
                        provider_id, owner or '?', len(group), primary.model,
                        primary.base_url, api_key_hint)
            for handle in group:
                logger.debug('[Ephemeral] slot handle=%s model=%s url=%s caps=%s',
                             handle.handle_id, handle.slot.model, handle.slot.base_url,
                             ','.join(sorted(handle.slot.capabilities)))
    except BaseException:
        dispose_ephemeral_slots(handles)
        raise


def mint_ephemeral_slot(**slot_spec) -> EphemeralSlotHandle:
    handle = prepare_ephemeral_slot(**slot_spec)
    publish_ephemeral_slots([handle])
    return handle


def dispose_ephemeral_slots(handles) -> list[bool]:
    handles = list(handles)
    owned = []
    for handle in handles:
        if isinstance(handle, EphemeralSlotHandle):
            owned.append(handle)
        elif handle is not None:
            logger.debug('[Ephemeral] dispose called with non-handle: %r', handle)
    if not owned:
        return [False] * len(handles)

    from .factory import get_dispatcher
    dispatcher = get_dispatcher()
    retired: list[EphemeralSlotHandle] = []
    published: list[EphemeralSlotHandle] = []
    with _lock, dispatcher._lock:
        for handle in owned:
            if handle.disposed:
                continue
            handle.disposed = True
            retired.append(handle)
            if _handles.pop(handle.handle_id, None) is not None:
                published.append(handle)
        removed_slots = dispatcher.slots.withdraw([handle.slot for handle in published])
    removed = {id(handle) for handle in published if id(handle.slot) in removed_slots}
    published_ids = {id(handle) for handle in published}
    first_error = None
    for handle in retired:
        try:
            _release_proxy_bypass(handle)
        except BaseException as exc:
            if first_error is None:
                first_error = exc
    for (owner, provider_id), group in _route_groups(
            handle for handle in retired if id(handle) in published_ids).items():
        removed_count = sum(id(handle) in removed for handle in group)
        lifetime = time.time() - group[0].minted_at
        _audit_slot('ephemeral_slot_dispose', handle=group[0].handle_id,
                    owner=owner, provider_id=provider_id, slots=len(group),
                    removed=removed_count, lifetime_ms=int(lifetime * 1000))
        logger.info('[Ephemeral] dispose provider=%s owner=%s slots=%d removed=%d lifetime=%.1fs',
                    provider_id, owner or '?', len(group), removed_count, lifetime)
    if first_error is not None:
        raise first_error
    return [id(handle) in removed for handle in handles]


def dispose_ephemeral_slot(handle: EphemeralSlotHandle) -> bool:
    return dispose_ephemeral_slots([handle])[0]


def count_ephemeral_slots() -> int:
    with _lock:
        return len(_handles)
