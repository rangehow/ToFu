"""lib/llm_dispatch/health_local.py — Background health checker for local endpoints (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass
import os
import threading
import time

import requests

from lib.http_transport.client import http_get
from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import audit_log, get_logger
from lib.model_routing import ModelRoutingError, OwnerBoundary, upsert_local_provider
from lib.proxy import register_no_proxy_url

from .discovery import discover_models, is_local_endpoint, is_raw_ip_host
from .discovery._url import _cidr_strings

logger = get_logger(__name__)

__all__ = [
    'start_local_health_checker',
    'stop_local_health_checker',
    'wake_local_health_checker',
    'check_once',
]

HEALTH_INTERVAL = int(os.environ.get('TOFU_LOCAL_HEALTH_INTERVAL', '60'))
PROBE_TIMEOUT = int(os.environ.get('TOFU_LOCAL_HEALTH_TIMEOUT', '4'))
COOLDOWN_ON_DEAD = int(os.environ.get('TOFU_LOCAL_HEALTH_COOLDOWN', '60'))
RESYNC_EVERY = int(os.environ.get('TOFU_LOCAL_HEALTH_RESYNC', '10'))

_thread = None
_stop_event = threading.Event()
_wake_event = threading.Event()
_thread_lock = threading.Lock()
_success_streak: dict[tuple, int] = {}


@dataclass(frozen=True, slots=True)
class _LocalHealthTarget:
    provider_id: str
    display_name: str
    endpoints: tuple[str, ...]
    configured_model_ids: frozenset[str]


def _local_health_targets(document: dict) -> list[_LocalHealthTarget]:
    rows = _bridge.call('health_local_targets', {
        'document': document,
        'cidrs': _cidr_strings(),
    })
    return [
        _LocalHealthTarget(
            provider_id=str(row['provider_id']),
            display_name=str(row['display_name']),
            endpoints=tuple(str(u) for u in row.get('endpoints') or ()),
            configured_model_ids=frozenset(str(m) for m in row.get('configured_model_ids') or ()),
        )
        for row in rows
    ]


def _get_dispatcher():
    try:
        from lib.llm_dispatch.factory import get_dispatcher
        return get_dispatcher()
    except Exception as e:
        logger.debug('[HealthLocal] Dispatcher unavailable: %s', e)
        return None


def _cooldown_matching_slots(match_fn, endpoint_url: str, seconds: int) -> int:
    disp = _get_dispatcher()
    if not disp:
        return 0
    deadline = time.time() + seconds
    target = endpoint_url.rstrip('/')
    n = 0
    for slot in list(disp.slots):
        if match_fn(slot) and (slot.base_url or '').rstrip('/') == target:
            with slot._lock:
                if slot.cooldown_until < deadline:
                    slot.cooldown_until = deadline
                    n += 1
    return n


def _clear_matching_cooldowns(match_fn, endpoint_url: str) -> int:
    disp = _get_dispatcher()
    if not disp:
        return 0
    target = endpoint_url.rstrip('/')
    n = 0
    now = time.time()
    for slot in list(disp.slots):
        if match_fn(slot) and (slot.base_url or '').rstrip('/') == target:
            with slot._lock:
                if slot.cooldown_until > now:
                    slot.cooldown_until = 0.0
                    slot.consecutive_errors = 0
                    n += 1
    return n


def _cooldown_endpoint_slots(prov_id: str, endpoint_url: str, seconds: int) -> int:
    return _cooldown_matching_slots(lambda s: s.provider_id == prov_id, endpoint_url, seconds)


def _clear_endpoint_cooldowns(prov_id: str, endpoint_url: str) -> int:
    return _clear_matching_cooldowns(lambda s: s.provider_id == prov_id, endpoint_url)


def _cooldown_ephemeral_endpoint(endpoint_url: str, seconds: int) -> int:
    return _cooldown_matching_slots(
        lambda s: (s.provider_id or '').startswith('ephemeral:'), endpoint_url, seconds)


def _clear_ephemeral_endpoint(endpoint_url: str) -> int:
    return _clear_matching_cooldowns(
        lambda s: (s.provider_id or '').startswith('ephemeral:'), endpoint_url)


def _ephemeral_slots_by_endpoint() -> dict:
    disp = _get_dispatcher()
    if not disp:
        return {}
    out: dict = {}
    for slot in list(disp.slots):
        if not (slot.provider_id or '').startswith('ephemeral:'):
            continue
        base_url = (slot.base_url or '').rstrip('/')
        if not base_url:
            continue
        if not is_local_endpoint(base_url) and not is_raw_ip_host(base_url):
            continue
        out.setdefault(base_url, slot.api_key or '')
    return out


def _check_ephemeral_endpoints() -> dict:
    endpoints = _ephemeral_slots_by_endpoint()
    if not endpoints:
        return {'endpoints_ok': 0, 'cooldowns': 0}
    n_ok = 0
    n_cool = 0
    for endpoint, api_key in endpoints.items():
        result = _check_endpoint(endpoint, api_key)
        if result['ok']:
            n_ok += 1
            cleared = _clear_ephemeral_endpoint(endpoint)
            if cleared:
                logger.info('[HealthLocal] ephemeral %s recovered — cleared %d cooldown(s)',
                            endpoint, cleared)
                audit_log('local_endpoint_recovered', provider_id='ephemeral', endpoint=endpoint)
        else:
            cooled = _cooldown_ephemeral_endpoint(endpoint, COOLDOWN_ON_DEAD)
            if cooled:
                n_cool += cooled
                logger.warning('[HealthLocal] ephemeral %s %s — cooled %d slot(s)',
                               endpoint, result['status'], cooled)
                audit_log('local_endpoint_down', provider_id='ephemeral',
                          endpoint=endpoint, reason=result['status'])
    return {'endpoints_ok': n_ok, 'cooldowns': n_cool}


def _rebuild_dispatcher_slots():
    disp = _get_dispatcher()
    if not disp:
        return
    try:
        disp.invalidate_configuration()
        disp.initialize()
        logger.info('[HealthLocal] Rebuilt dispatcher: %d slots', len(disp.slots))
    except Exception as e:
        logger.error('[HealthLocal] Slot rebuild failed: %s', e, exc_info=True)


def _check_endpoint(endpoint_url: str, api_key: str) -> dict:
    if not endpoint_url:
        return {'ok': False, 'status': 'no-url'}
    headers = {'User-Agent': 'Tofu/1.0'}
    if api_key:
        headers['Authorization'] = 'Bearer %s' % api_key
    register_no_proxy_url(endpoint_url)

    def _get(url):
        try:
            return http_get(url, headers=headers, timeout=PROBE_TIMEOUT), None
        except requests.Timeout as e:
            logger.debug('[health_local] _get caught %s: %s', type(e).__name__, e)
            return None, 'timeout'
        except requests.RequestException as e:
            logger.debug('[health_local] _get caught %s: %s', type(e).__name__, e)
            return None, 'unreachable: %s' % e

    base = endpoint_url.rstrip('/')
    resp, err = _get(base + '/models')
    if err is not None:
        return {'ok': False, 'status': err}

    effective = base
    if not resp.ok and resp.status_code == 404:
        fb = _bridge.call('url_bare_origin_v1_fallback', {
            'effective_base': base, 'models_path': '',
        })
        if fb:
            resp2, err2 = _get(fb[1])
            if err2 is None and resp2.ok:
                resp = resp2
                effective = fb[0]
                logger.info('[HealthLocal] %s /models 404 — fell back to /v1', base)

    if not resp.ok:
        return {'ok': False, 'status': 'http-%d' % resp.status_code}
    try:
        data = resp.json()
    except (ValueError, TypeError) as e:
        logger.debug('[health_local] _check_endpoint caught %s: %s', type(e).__name__, e)
        return {'ok': False, 'status': 'bad-json: %s' % e}

    served = {
        (m.get('id') or '').strip()
        for m in (data.get('data') or [])
        if (m.get('id') or '').strip()
    }
    return {'ok': True, 'status': 'ok', 'served_models': served, 'effective_url': effective}


def check_once(*, boundary: OwnerBoundary | None = None, repository=None) -> dict:
    if boundary is None or repository is None:
        from .autodiscover_local import _runtime_context
        runtime_context = _runtime_context()
        if runtime_context is None:
            return {
                'providers': 0, 'endpoints_ok': 0, 'cooldowns': 0,
                'resynced': 0, 'owner_enumeration_required': True,
            }
        runtime_boundary, runtime_repository = runtime_context
        boundary = boundary or runtime_boundary
        repository = repository or runtime_repository
    try:
        authority = repository.get(boundary)
    except ModelRoutingError as exc:
        logger.warning('[HealthLocal] Cannot load model-routing authority: %s', exc)
        return {
            'providers': 0, 'endpoints_ok': 0, 'cooldowns': 0,
            'resynced': 0, 'authority_unavailable': True,
        }
    targets = _local_health_targets(authority.document) if authority.revision > 0 else []

    n_endpoints_ok = 0
    n_cooldown = 0
    n_resynced = 0
    rebuilt = False
    for target in targets:
        for endpoint in target.endpoints:
            result = _check_endpoint(endpoint, '')
            streak_key = (target.provider_id, endpoint)
            if not result['ok']:
                _success_streak[streak_key] = 0
                cooled = _cooldown_endpoint_slots(target.provider_id, endpoint, COOLDOWN_ON_DEAD)
                if cooled:
                    n_cooldown += cooled
                    logger.warning('[HealthLocal] %s @ %s %s — cooled %d slot(s)',
                                   target.provider_id, endpoint, result['status'], cooled)
                    audit_log('local_endpoint_down', provider_id=target.provider_id,
                              endpoint=endpoint, reason=result['status'],
                              owner_user_id=boundary.owner_user_id)
                continue

            n_endpoints_ok += 1
            effective = result.get('effective_url') or endpoint
            served_ids = set(result['served_models'])
            cleared = _clear_endpoint_cooldowns(target.provider_id, endpoint)
            if cleared:
                logger.info('[HealthLocal] %s @ %s recovered — cleared %d cooldown(s)',
                            target.provider_id, endpoint, cleared)
                audit_log('local_endpoint_recovered', provider_id=target.provider_id,
                          endpoint=endpoint, owner_user_id=boundary.owner_user_id)
            _success_streak[streak_key] = _success_streak.get(streak_key, 0) + 1

            managed = target.provider_id.startswith(('auto_', 'managed_'))
            periodic = _success_streak[streak_key] % max(1, RESYNC_EVERY) == 0
            if (not managed or len(target.endpoints) != 1
                    or (served_ids == set(target.configured_model_ids)
                        and effective == endpoint and not periodic)):
                continue
            try:
                models = discover_models(effective, '')
            except Exception as exc:
                logger.warning('[HealthLocal] Discovery failed for %s: %s', effective, exc, exc_info=True)
                continue
            if not models:
                continue
            try:
                mutation = upsert_local_provider(
                    repository, boundary, provider_id=target.provider_id,
                    display_name=target.display_name, base_url=effective, models=models,
                )
            except ModelRoutingError as exc:
                logger.warning('[HealthLocal] v2 refresh failed for %s: %s',
                               target.provider_id, exc, exc_info=True)
                continue
            if not mutation.changed:
                continue
            n_resynced += 1
            rebuilt = True
            new_ids = {model['model_id'] for model in models}
            added = sorted(new_ids - set(target.configured_model_ids))
            removed = sorted(set(target.configured_model_ids) - new_ids)
            logger.info('[HealthLocal] Provider %s model state updated (+%d / -%d): added=%s removed=%s',
                        target.provider_id, len(added), len(removed), added[:5], removed[:5])
            audit_log('local_endpoint_models_updated', provider_id=target.provider_id,
                      added=added, removed=removed, owner_user_id=boundary.owner_user_id,
                      model_routing_revision=mutation.authority.revision)

    if rebuilt:
        _rebuild_dispatcher_slots()
    ephemeral = _check_ephemeral_endpoints()
    return {
        'providers': len(targets),
        'endpoints_ok': n_endpoints_ok + ephemeral['endpoints_ok'],
        'cooldowns': n_cooldown + ephemeral['cooldowns'],
        'resynced': n_resynced,
    }


def _poll_job(label: str, fn, now: float) -> float | None:
    try:
        raw_delay = fn(now=now).get('next_poll_s')
        return max(0.0, float(raw_delay)) if raw_delay is not None else None
    except Exception as e:
        logger.error('[%s] sweep failed: %s', label, e, exc_info=True)
        return None


def _loop():
    logger.info('[HealthLocal] local-endpoint monitor started (health_interval=%ds, timeout=%ds)',
                HEALTH_INTERVAL, PROBE_TIMEOUT)
    next_health_at = time.monotonic() + 5.0
    while not _stop_event.is_set():
        now = time.monotonic()
        if now >= next_health_at:
            try:
                check_once()
            except Exception as e:
                logger.error('[HealthLocal] Cycle failed: %s', e, exc_info=True)
            next_health_at = time.monotonic() + max(1.0, HEALTH_INTERVAL)

        from .autodiscover_local import poll_if_due as disc_poll
        from .provider_catalog_sync import poll_if_due as cat_poll
        from lib.model_routing.template_supply import poll_if_due as sup_poll
        delays = [
            _poll_job('AutoDiscover', disc_poll, now),
            _poll_job('CatalogSync', cat_poll, now),
            _poll_job('TemplateSupply', sup_poll, now),
        ]
        now = time.monotonic()
        waits = [max(0.0, next_health_at - now)] + [d for d in delays if d is not None]
        if _wake_event.wait(max(0.01, min(waits))):
            _wake_event.clear()
    logger.info('[HealthLocal] local-endpoint monitor stopped')


def wake_local_health_checker() -> bool:
    with _thread_lock:
        thread = _thread
    if thread is None or not thread.is_alive():
        return False
    _wake_event.set()
    return True


def start_local_health_checker() -> bool:
    global _thread
    with _thread_lock:
        if _thread is not None and _thread.is_alive():
            return False
        _stop_event.clear()
        _wake_event.clear()
        _thread = threading.Thread(target=_loop, name='local-endpoint-monitor', daemon=True)
        _thread.start()
    return True


def stop_local_health_checker(timeout: float = 2.0) -> bool:
    global _thread
    _stop_event.set()
    _wake_event.set()
    with _thread_lock:
        thread = _thread
    if thread is None:
        return True
    try:
        wait_seconds = max(0.0, float(timeout))
    except (TypeError, ValueError, OverflowError):
        wait_seconds = 2.0
    if thread is not threading.current_thread():
        thread.join(timeout=wait_seconds)
    if thread.is_alive():
        return False
    with _thread_lock:
        if _thread is thread:
            _thread = None
    return True
