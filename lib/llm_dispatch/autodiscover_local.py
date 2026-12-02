"""lib/llm_dispatch/autodiscover_local.py — Auto-discovery of well-known local engine ports (Rust-backed)."""

from __future__ import annotations

import os
import socket
import threading
import time

from lib.config_dir import config_path
from lib.json_store import read_json, update_json_atomic
from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import audit_log, get_logger
from lib.model_routing import (
    ModelRoutingError,
    ModelRoutingRepository,
    OwnerBoundary,
    connection_urls,
    upsert_local_provider,
)
from lib.proxy import register_no_proxy_url

from .discovery import discover_models

logger = get_logger(__name__)

__all__ = [
    'WELL_KNOWN_ENGINES',
    'poll_if_due',
    'sweep_once',
    'start_local_autodiscovery',
    'stop_local_autodiscovery',
    'trigger_local_autodiscovery',
]

WELL_KNOWN_ENGINES = (
    {'engine': 'ollama', 'name': 'Ollama', 'host': '127.0.0.1', 'port': 11434},
    {'engine': 'vllm', 'name': 'vLLM', 'host': '127.0.0.1', 'port': 8000},
    {'engine': 'sglang', 'name': 'SGLang', 'host': '127.0.0.1', 'port': 30000},
    {'engine': 'llamacpp', 'name': 'llama.cpp', 'host': '127.0.0.1', 'port': 8080},
)

_CONNECT_TIMEOUT = 1.0
_DISCOVER_TIMEOUT = 3


def _env_seconds(name: str, default: float, minimum: float, maximum: float) -> float:
    try:
        value = float(os.environ.get(name, str(default)))
    except (TypeError, ValueError, OverflowError):
        value = default
    return min(maximum, max(minimum, value))


_BOOT_DELAY = _env_seconds('TOFU_LOCAL_AUTODISCOVER_DELAY', 5.0, 0.0, 300.0)
_SWEEP_INTERVAL = _env_seconds('TOFU_LOCAL_AUTODISCOVER_INTERVAL', 120.0, 10.0, 3600.0)
_MAX_PROBE_INTERVAL = max(
    _SWEEP_INTERVAL,
    _env_seconds('TOFU_LOCAL_AUTODISCOVER_MAX_INTERVAL', 900.0, _SWEEP_INTERVAL, 3600.0),
)
_STATE_PATH = config_path('local_autodiscover.json')

_schedule_lock = threading.Lock()
_runtime_enabled = True
_next_sweep_at: float | None = None
_last_open_keys: set[str] = set()
_empty_keys: set[str] = set()
_probe_due_at: dict[str, float] = {}
_next_probe_delay: dict[str, float] = {}
_force_full_probe = False
_schedule_generation = 0


def _disabled() -> bool:
    return os.environ.get('TOFU_LOCAL_AUTODISCOVER', '1').strip().lower() in (
        '0', 'false', 'no', 'off')


def _port_key(host: str, port: int) -> str:
    return str(_bridge.call('url_port_key', {'host': str(host or ''), 'port': int(port)}))


def _parse_host_port(raw: str, default_port: int) -> tuple:
    res = _bridge.call('url_parse_host_port', {
        'raw': str(raw or ''),
        'default_port': int(default_port),
    })
    return str(res[0]), int(res[1])


def _candidates() -> list:
    return list(_bridge.call('autodiscover_candidates', {
        'ollama_host': os.environ.get('OLLAMA_HOST', '').strip(),
    }))


def _runtime_context() -> tuple[OwnerBoundary, ModelRoutingRepository] | None:
    from runtime_guards import load_deployment_configuration
    if load_deployment_configuration().mode != 'personal':
        return None
    from lib.identity import PERSONAL_USER_ID
    return OwnerBoundary.create(PERSONAL_USER_ID), ModelRoutingRepository()


def _covered_port_keys(document: dict) -> set:
    all_urls = [raw for urls in connection_urls(document).values() for raw in urls]
    return set(_bridge.call('autodiscover_covered_port_keys', {'urls': all_urls}))


def _state_owner_key(boundary: OwnerBoundary) -> str:
    return '%s:%d' % (boundary.tenant_id, boundary.owner_user_id)


def _normalized_state(value) -> dict:
    return dict(_bridge.call('autodiscover_normalized_state', {'value': value}))


def _load_state(boundary: OwnerBoundary) -> dict:
    st = read_json(_STATE_PATH, default=None)
    if not isinstance(st, dict):
        return {'added': {}, 'dismissed': []}
    owners = st.get('owners')
    if isinstance(owners, dict):
        return _normalized_state(owners.get(_state_owner_key(boundary)))
    return _normalized_state(st)


def _save_state(boundary: OwnerBoundary, state: dict) -> None:
    try:
        owner_key = _state_owner_key(boundary)

        def _mutate(current):
            current = current if isinstance(current, dict) else {}
            owners = current.get('owners')
            if not isinstance(owners, dict):
                owners = {}
            owners[owner_key] = _normalized_state(state)
            return {'version': 2, 'owners': owners}

        update_json_atomic(_STATE_PATH, _mutate, default={})
    except Exception as e:
        logger.warning('[AutoDiscover] state persist failed: %s', e)


def _port_open(host: str, port: int, timeout: float = _CONNECT_TIMEOUT) -> bool:
    try:
        with socket.create_connection((host, port), timeout=timeout):
            return True
    except OSError as e:
        logger.debug('[AutoDiscover] %s:%d closed: %s', host, port, e)
        return False


def _discover(base_url: str):
    register_no_proxy_url(base_url)
    return discover_models(base_url, '', timeout=_DISCOVER_TIMEOUT,
                           return_effective=True, quiet_not_found=True)


def _provider_id(candidate: dict) -> str:
    return 'auto_%s_%d' % (candidate['engine'], candidate['port'])


def _rebuild_slots() -> None:
    from .health_local import _rebuild_dispatcher_slots
    _rebuild_dispatcher_slots()


def sweep_once(
    port_open=None,
    discover=None,
    rebuild=None,
    probe_due=None,
    *,
    boundary: OwnerBoundary | None = None,
    repository=None,
) -> dict:
    stats = {
        'scanned': 0, 'open': [], 'probed': 0, 'probed_keys': [],
        'deferred': [], 'empty': [], 'failed': [], 'unpersisted': [],
        'added': [], 'authority_loaded': False,
    }
    if _disabled():
        stats['disabled'] = True
        return stats
    port_open = port_open or _port_open
    discover = discover or _discover
    if boundary is None or repository is None:
        runtime_context = _runtime_context()
        if runtime_context is None:
            stats['owner_enumeration_required'] = True
            return stats
        runtime_boundary, runtime_repository = runtime_context
        boundary = boundary or runtime_boundary
        repository = repository or runtime_repository
    try:
        authority = repository.get(boundary)
    except ModelRoutingError as e:
        logger.warning('[AutoDiscover] cannot load model-routing authority: %s', e)
        return stats
    if authority.revision <= 0:
        stats['authority_inactive'] = True
        return stats
    stats['authority_loaded'] = True
    covered = _covered_port_keys(authority.document)
    state = _load_state(boundary)

    provider_ids = sorted({
        str(row.get('provider_id'))
        for row in authority.document['providers']
        if isinstance(row, dict) and row.get('provider_id')
    })
    reconciled = _bridge.call('autodiscover_reconcile_deleted', {
        'provider_ids': provider_ids,
        'covered': sorted(covered),
        'state': state,
    })
    if reconciled.get('changed'):
        state = reconciled['state']
        _save_state(boundary, state)
        logger.info('[AutoDiscover] %d auto provider(s) deleted by user — dismissed: %s',
                    len(reconciled['gone']), reconciled['gone'])

    dismissed = set(state['dismissed'])
    for cand in _candidates():
        key = _port_key(cand['host'], cand['port'])
        stats['scanned'] += 1
        if key in covered or key in dismissed:
            continue
        try:
            if not port_open(cand['host'], cand['port']):
                continue
            stats['open'].append(key)
            if probe_due is not None and not probe_due(key):
                stats['deferred'].append(key)
                continue
            stats['probed'] += 1
            stats['probed_keys'].append(key)
            base = 'http://%s:%d/v1' % (cand['host'], cand['port'])
            models, effective = discover(base)
        except Exception as e:
            logger.warning('[AutoDiscover] probe of %s failed: %s', key, e)
            stats['failed'].append(key)
            continue
        if not models:
            stats['empty'].append(key)
            logger.debug('[AutoDiscover] %s answers but serves no models', key)
            continue
        provider_id = _provider_id(cand)
        try:
            mutation = upsert_local_provider(
                repository, boundary, provider_id=provider_id,
                display_name='%s (auto)' % cand['name'],
                base_url=effective, models=models,
                require_unclaimed_connection=True,
            )
        except ModelRoutingError as e:
            logger.error('[AutoDiscover] model-routing persist failed for %s: %s',
                         provider_id, e, exc_info=True)
            stats['unpersisted'].append(key)
            continue
        if not mutation.changed:
            continue
        state['added'][key] = provider_id
        _save_state(boundary, state)
        covered.add(key)
        stats['added'].append({
            'engine': cand['engine'], 'endpoint': effective,
            'n_models': len(models), 'provider_id': provider_id, 'key': key,
            'model_routing_revision': mutation.authority.revision,
        })
        logger.info('[AutoDiscover] %s (%s) serves %d model(s) — provider %r auto-configured',
                    cand['name'], effective, len(models), provider_id)
        audit_log('local_provider_autodiscovered', engine=cand['engine'],
                  endpoint=effective, n_models=len(models), provider_id=provider_id,
                  owner_user_id=boundary.owner_user_id,
                  model_routing_revision=mutation.authority.revision)

    if stats['added']:
        try:
            (rebuild or _rebuild_slots)()
        except Exception as e:
            logger.error('[AutoDiscover] slot rebuild failed: %s', e, exc_info=True)
    return stats


def _inactive_poll_stats(reason: str) -> dict:
    return {reason: True, 'scheduled': False, 'next_poll_s': None}


def _remaining_poll_delay_locked(clock_now: float) -> float:
    deadline = clock_now if _next_sweep_at is None else _next_sweep_at
    return max(0.0, deadline - clock_now)


def _record_poll_result(stats: dict, *, clock_now: float, generation: int,
                        previous_empty: set[str]) -> dict:
    global _last_open_keys, _empty_keys
    with _schedule_lock:
        if generation != _schedule_generation or not stats.get('authority_loaded'):
            stats['next_poll_s'] = _remaining_poll_delay_locked(clock_now)
            return stats
        open_keys = set(stats['open'])
        probed_keys = set(stats['probed_keys'])
        added_keys = {row['key'] for row in stats['added']}

        for key in set(_probe_due_at) - open_keys:
            _probe_due_at.pop(key, None)
            _next_probe_delay.pop(key, None)
        for key in probed_keys:
            if key in added_keys:
                _probe_due_at.pop(key, None)
                _next_probe_delay.pop(key, None)
                continue
            delay = max(_SWEEP_INTERVAL, _next_probe_delay.get(key, _SWEEP_INTERVAL))
            _probe_due_at[key] = clock_now + delay
            _next_probe_delay[key] = min(_MAX_PROBE_INTERVAL, max(_SWEEP_INTERVAL, delay * 2.0))

        current_empty = (previous_empty & open_keys) - probed_keys
        current_empty.update(stats['empty'])
        newly_empty = sorted(current_empty - previous_empty)
        _empty_keys = current_empty
        _last_open_keys = open_keys
        stats['next_poll_s'] = _remaining_poll_delay_locked(clock_now)

    if newly_empty:
        logger.info(
            '[AutoDiscover] %s answers but serves no models; full HTTP probes '
            'back off to <=%.0fs while TCP topology checks remain %.0fs',
            ', '.join(newly_empty), _MAX_PROBE_INTERVAL, _SWEEP_INTERVAL)
    return stats


def poll_if_due(*, now: float | None = None, port_open=None,
                discover=None, rebuild=None, boundary=None, repository=None) -> dict:
    global _next_sweep_at, _force_full_probe
    if _disabled():
        return _inactive_poll_stats('disabled')
    clock_now = time.monotonic() if now is None else float(now)
    with _schedule_lock:
        if not _runtime_enabled:
            return _inactive_poll_stats('stopped')
        if _next_sweep_at is None:
            _next_sweep_at = clock_now + _BOOT_DELAY
        if clock_now < _next_sweep_at and not _force_full_probe:
            return {'scheduled': False, 'next_poll_s': _next_sweep_at - clock_now}
        generation = _schedule_generation
        force_full = _force_full_probe
        _force_full_probe = False
        previous_open = set(_last_open_keys)
        previous_empty = set(_empty_keys)
        due_at = dict(_probe_due_at)
        _next_sweep_at = clock_now + _SWEEP_INTERVAL

    def _probe_is_due(key: str) -> bool:
        return force_full or key not in previous_open or clock_now >= due_at.get(key, 0.0)

    stats = sweep_once(port_open=port_open, discover=discover, rebuild=rebuild,
                       probe_due=_probe_is_due, boundary=boundary, repository=repository)
    stats['scheduled'] = True
    return _record_poll_result(stats, clock_now=clock_now, generation=generation,
                               previous_empty=previous_empty)


def trigger_local_autodiscovery(*, reset_backoff: bool = True) -> bool:
    global _next_sweep_at, _force_full_probe, _schedule_generation
    if _disabled():
        return False
    with _schedule_lock:
        if not _runtime_enabled:
            return False
        _schedule_generation += 1
        _force_full_probe = True
        _next_sweep_at = 0.0
        if reset_backoff:
            _probe_due_at.clear()
            _next_probe_delay.clear()
    try:
        from .health_local import wake_local_health_checker
        return wake_local_health_checker()
    except Exception as exc:
        logger.debug('[AutoDiscover] shared-monitor wake failed: %s', exc)
        return False


def start_local_autodiscovery() -> bool:
    global _runtime_enabled, _next_sweep_at, _force_full_probe, _schedule_generation
    if _disabled():
        logger.info('[AutoDiscover] disabled via TOFU_LOCAL_AUTODISCOVER=0')
        return False
    if _runtime_context() is None:
        logger.info('[AutoDiscover] disabled outside personal mode')
        return False
    with _schedule_lock:
        was_enabled = _runtime_enabled
        _runtime_enabled = True
        _schedule_generation += 1
        _force_full_probe = False
        _next_sweep_at = time.monotonic() + _BOOT_DELAY
    from .health_local import start_local_health_checker, wake_local_health_checker
    started = start_local_health_checker()
    wake_local_health_checker()
    return bool(started or not was_enabled)


def stop_local_autodiscovery(timeout: float = 2.0) -> bool:
    del timeout
    global _runtime_enabled, _next_sweep_at, _force_full_probe, _schedule_generation
    with _schedule_lock:
        _runtime_enabled = False
        _schedule_generation += 1
        _force_full_probe = False
        _next_sweep_at = None
        _last_open_keys.clear()
        _empty_keys.clear()
        _probe_due_at.clear()
        _next_probe_delay.clear()
    try:
        from .health_local import wake_local_health_checker
        wake_local_health_checker()
    except Exception as exc:
        logger.debug('[AutoDiscover] shared-monitor wake failed: %s', exc)
    return True
