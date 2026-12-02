"""lib/llm_dispatch/provider_catalog_sync.py — Remote provider catalog sync (Rust-backed)."""

from __future__ import annotations

import os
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
)
from lib.model_routing.offering_metadata import discovery_context_budget

from .discovery import discover_models
from .discovery._url import _cidr_strings

logger = get_logger(__name__)

__all__ = [
    'import_listed_models',
    'poll_if_due',
    'sweep_once',
    'start_provider_catalog_sync',
    'stop_provider_catalog_sync',
    'trigger_provider_catalog_sync',
]

_DISCOVER_TIMEOUT = 10
_MAX_CATALOG_MODELS = 200
_MAX_ADDITIONS_PER_PROVIDER = 32


def _env_seconds(name: str, default: float, minimum: float, maximum: float) -> float:
    try:
        value = float(os.environ.get(name, str(default)))
    except (TypeError, ValueError, OverflowError):
        value = default
    return min(maximum, max(minimum, value))


_BOOT_DELAY = _env_seconds('TOFU_MODEL_CATALOG_SYNC_DELAY', 600.0, 0.0, 3600.0)
_SYNC_INTERVAL = _env_seconds('TOFU_MODEL_CATALOG_SYNC_INTERVAL', 6.0 * 3600.0, 900.0, 86400.0)
_STATE_PATH = config_path('model_catalog_sync.json')

_schedule_lock = threading.Lock()
_runtime_enabled = True
_next_sync_at: float | None = None
_force_sync = False
_schedule_generation = 0
_failure_counts: dict[str, int] = {}


def _disabled() -> bool:
    return os.environ.get('TOFU_MODEL_CATALOG_SYNC', '1').strip().lower() in (
        '0', 'false', 'no', 'off')


def _runtime_context() -> tuple[OwnerBoundary, ModelRoutingRepository] | None:
    from .autodiscover_local import _runtime_context as _shared_runtime_context
    return _shared_runtime_context()


def _stable_id(kind: str, *parts: object) -> str:
    return str(_bridge.call('catalog_stable_id', {
        'kind': str(kind),
        'parts': [str(p) for p in parts],
    }))


def _state_owner_key(boundary: OwnerBoundary) -> str:
    return '%s:%d' % (boundary.tenant_id, boundary.owner_user_id)


def _normalized_state(value) -> dict:
    return dict(_bridge.call('catalog_normalized_state', {'value': value}))


def _load_state(boundary: OwnerBoundary) -> dict:
    st = read_json(_STATE_PATH, default=None)
    if not isinstance(st, dict):
        return {'added': {}, 'dismissed': {}}
    owners = st.get('owners')
    if isinstance(owners, dict):
        return _normalized_state(owners.get(_state_owner_key(boundary)))
    return {'added': {}, 'dismissed': {}}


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
        logger.warning('[CatalogSync] state persist failed: %s', e)


def _eligible_targets(document: dict) -> list:
    return list(_bridge.call('catalog_eligible_targets', {
        'document': document,
        'cidrs': _cidr_strings(),
    }))


def _resolve_api_key(repository, boundary: OwnerBoundary, secret_reference: str) -> str:
    from lib.model_routing.dispatch_adapter import decode_credential_secret
    try:
        plaintext = repository.resolve_secret(boundary, secret_reference)
        api_key, _oauth, _headers = decode_credential_secret(plaintext, kind='api_key')
        return api_key or ''
    except Exception as e:
        logger.debug('[CatalogSync] secret resolve failed: %s', e)
        return ''


def _known_model_ids(document: dict, access_id: str) -> set:
    return set(_bridge.call('catalog_known_model_ids', {
        'document': document,
        'access_id': str(access_id or ''),
    }))


def _capabilities(raw) -> list:
    return list(_bridge.call('catalog_sanitize_capabilities', {'raw': raw}))


def _append_synced_models(repository, boundary: OwnerBoundary, target: dict,
                          models: list) -> tuple[int, int]:
    access_id = target['access_id']
    connection_id = target['connection_id']
    from lib.model_routing.inference import profile_from_metadata

    def _mutate(working: dict):
        known = _known_model_ids(working, access_id)
        from lib.model_routing.catalog_identity import inherit_discovered_metadata
        inherited = inherit_discovered_metadata(models, working['models'])
        appended = False
        priority_base = len(working.get('offerings') or [])
        for offset, row in enumerate(inherited):
            model_id = str(row.get('model_id') or '').strip()
            if not model_id or model_id in known:
                continue
            offering_id = _stable_id('offering', access_id, model_id)
            working['offerings'].append({
                'offering_id': offering_id,
                'provider_access_id': access_id,
                'identity_state': 'pending_identity',
                'pending_model_id': model_id,
                'enabled': True,
                'stale': False,
                'capabilities': _capabilities(row.get('capabilities')),
                'inherited_model_fields': row['inherited_model_fields'],
                'inference_profile': profile_from_metadata(row, source='provider_catalog'),
                'context_window': discovery_context_budget(row),
                'priority': priority_base + offset,
            })
            working['deployments'].append({
                'deployment_id': _stable_id('deployment', access_id, connection_id, model_id),
                'offering_id': offering_id,
                'connection_id': connection_id,
                'wire_model_id': model_id,
                'identity_confidence': 'pending',
                'probe_status': 'unprobed',
                'priority': priority_base + offset,
            })
            known.add(model_id)
            appended = True
        from lib.model_routing.catalog_identity import reconcile_catalog_identities
        bound = reconcile_catalog_identities(working, access_id=access_id)
        return working if appended or bound else None

    authority = repository.mutate(boundary, _mutate)
    return len(models), authority.revision


def _withdraw_ineligible_synced(repository, boundary: OwnerBoundary,
                                 access_id: str, model_ids: set[str]) -> list[str]:
    if not model_ids:
        return []
    withdrawn: list[str] = []

    def _mutate(working: dict):
        res = _bridge.call('catalog_withdraw_ineligible', {
            'working': working,
            'access_id': str(access_id),
            'model_ids': sorted(model_ids),
        })
        if not res.get('changed'):
            return None
        withdrawn.extend(res.get('withdrawn') or ())
        updated = res['working']
        working['offerings'] = updated['offerings']
        working['deployments'] = updated['deployments']
        return working

    repository.mutate(boundary, _mutate)
    if withdrawn:
        logger.info('[CatalogSync] withdrew %d ineligible synced model(s) on %s: %s',
                    len(withdrawn), access_id, withdrawn)
    return withdrawn


def _withdraw_plan_offline_supply(repository, boundary: OwnerBoundary,
                                  provider_id: str, model_ids: set[str]) -> list[str]:
    if not model_ids:
        return []
    from lib.oauth.plan_accounts import reconcile_plan_supply
    withdrawn: list[str] = []

    def _mutate(working: dict):
        found = reconcile_plan_supply(
            working, provider_id, [{'model_id': mid} for mid in sorted(model_ids)])
        if not found:
            return None
        withdrawn.extend(found)
        return working

    repository.mutate(boundary, _mutate)
    if withdrawn:
        logger.info('[CatalogSync] withdrew %d unlisted plan model(s) on %s: %s',
                    len(withdrawn), provider_id, sorted(set(withdrawn)))
    return sorted(set(withdrawn))


def _adopt_declared_display_names(repository, boundary: OwnerBoundary,
                                  access_id: str, models: list) -> int:
    declared = {
        str(row.get('model_id')): str(row['display_name']).strip()
        for row in models
        if isinstance(row, dict) and row.get('model_id')
        and isinstance(row.get('display_name'), str) and row['display_name'].strip()
    }
    if not declared:
        return 0
    adopted = 0

    def _mutate(working: dict):
        nonlocal adopted
        by_identity = {(row['creator_id'], row['model_id']): row
                       for row in working.get('models') or []}
        changed = False
        for offering in working.get('offerings') or []:
            if offering.get('provider_access_id') != access_id:
                continue
            ref = offering.get('model') or {}
            model = by_identity.get((ref.get('creator_id'), ref.get('model_id')))
            if model is None:
                continue
            from lib.model_routing.display_names import (
                is_derived_display_name, resolve_display_name)
            model_id = str(model.get('model_id'))
            name = declared.get(model_id)
            if not name or not is_derived_display_name(model.get('display_name'), model_id):
                continue
            name = resolve_display_name(model_id, name)
            if name == model.get('display_name'):
                continue
            model['display_name'] = name
            adopted += 1
            changed = True
        return working if changed else None

    repository.mutate(boundary, _mutate)
    return adopted


def _log_failure(target: dict, error) -> None:
    access_id = target['access_id']
    count = _failure_counts.get(access_id, 0) + 1
    _failure_counts[access_id] = count
    (logger.warning if count == 1 else logger.debug)(
        '[CatalogSync] %s (%s) catalog listing failed (x%d): %s',
        target['display_name'], target['base_url'], count, error)


def sweep_once(discover=None, *, boundary: OwnerBoundary | None = None,
               repository=None) -> dict:
    stats = {
        'scanned': 0, 'skipped_no_key': [], 'skipped_aggregator': [],
        'empty': [], 'failed': [], 'unchanged': [], 'added': [],
        'withdrawn': [], 'plan_withdrawn': [], 'truncated': [],
        'authority_loaded': False,
    }
    if _disabled():
        stats['disabled'] = True
        return stats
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
        logger.warning('[CatalogSync] cannot load model-routing authority: %s', e)
        return stats
    if authority.revision <= 0:
        stats['authority_inactive'] = True
        return stats
    stats['authority_loaded'] = True
    document = authority.document
    state = _load_state(boundary)

    reconciled = _bridge.call('catalog_reconcile_deleted', {
        'document': document,
        'state': state,
    })
    if reconciled.get('changed'):
        state = reconciled['state']
        for ev in reconciled.get('events') or ():
            logger.info('[CatalogSync] %d synced model(s) deleted by user on %s — dismissed: %s',
                        len(ev['gone']), ev['access_id'], ev['gone'])
        _save_state(boundary, state)

    for target in _eligible_targets(document):
        stats['scanned'] += 1
        access_id = target['access_id']
        api_key = _resolve_api_key(repository, boundary, target['secret_reference'])
        if not api_key:
            stats['skipped_no_key'].append(access_id)
            continue
        try:
            models = (discover(target['base_url'], api_key) if discover else
                      discover_models(target['base_url'], api_key,
                                      timeout=_DISCOVER_TIMEOUT,
                                      quiet_not_found=True,
                                      protocol=target['protocol'],
                                      extra_headers=target['extra_headers']))
        except Exception as e:
            _log_failure(target, e)
            stats['failed'].append(access_id)
            continue
        _failure_counts.pop(access_id, None)
        if not models:
            stats['empty'].append(access_id)
            continue
        if len(models) > _MAX_CATALOG_MODELS:
            stats['skipped_aggregator'].append(access_id)
            logger.info('[CatalogSync] %s exposes %d models (>%d) — aggregator-scale catalog, skipping',
                        target['display_name'], len(models), _MAX_CATALOG_MODELS)
            continue
        from lib.model_info.catalog_supply import declares_chat_supply, eligible_catalog_rows
        from lib.oauth.subscriptions import plan_subscription
        is_plan = plan_subscription(str(target['provider_id'] or '')) is not None
        listed = [row for row in models if isinstance(row, dict)]
        eligible = eligible_catalog_rows(listed)
        eligible_ids = {str(row['model_id']).strip() for row in eligible}
        ineligible_ids = {
            str(row.get('model_id')).strip() for row in listed
            if str(row.get('model_id') or '').strip()
            and str(row.get('model_id')).strip() not in eligible_ids}
        try:
            withdrawn = _withdraw_ineligible_synced(repository, boundary, access_id, ineligible_ids)
            adopted = _adopt_declared_display_names(repository, boundary, access_id, eligible)
            plan_withdrawn = (
                _withdraw_plan_offline_supply(
                    repository, boundary, str(target['provider_id'] or ''), eligible_ids)
                if is_plan else [])
        except ModelRoutingError as e:
            logger.error('[CatalogSync] supply reconcile failed for %s: %s', access_id, e, exc_info=True)
            stats['failed'].append(access_id)
            continue
        if withdrawn:
            stats['withdrawn'].append({
                'access_id': access_id, 'provider_id': target['provider_id'], 'models': withdrawn,
            })
            remaining = set(withdrawn)
            state['added'][access_id] = [
                mid for mid in state['added'].get(access_id) or [] if mid not in remaining]
            if not state['added'][access_id]:
                state['added'].pop(access_id, None)
            _save_state(boundary, state)
        if plan_withdrawn:
            stats['plan_withdrawn'].append({
                'access_id': access_id, 'provider_id': target['provider_id'], 'models': plan_withdrawn,
            })
        if withdrawn or adopted or plan_withdrawn:
            authority = repository.get(boundary)
            document = authority.document
        models = ([row for row in eligible if declares_chat_supply(row)] if is_plan else eligible)
        known = _known_model_ids(document, access_id)
        dismissed = set(state['dismissed'].get(access_id) or [])
        new_models = [
            row for row in models
            if isinstance(row, dict)
            and str(row.get('model_id') or '').strip()
            and str(row.get('model_id')).strip() not in known
            and str(row.get('model_id')).strip() not in dismissed
        ]
        if not new_models:
            stats['unchanged'].append(access_id)
            continue
        if len(new_models) > _MAX_ADDITIONS_PER_PROVIDER:
            stats['truncated'].append(access_id)
            logger.info('[CatalogSync] %s has %d new models — importing the first %d this pass',
                        target['display_name'], len(new_models), _MAX_ADDITIONS_PER_PROVIDER)
            new_models = new_models[:_MAX_ADDITIONS_PER_PROVIDER]
        try:
            _count, revision = _append_synced_models(repository, boundary, target, new_models)
        except ModelRoutingError as e:
            logger.error('[CatalogSync] model-routing persist failed for %s: %s', access_id, e, exc_info=True)
            stats['failed'].append(access_id)
            continue
        added_ids = sorted(str(row['model_id']).strip() for row in new_models)
        state['added'].setdefault(access_id, [])
        for mid in added_ids:
            if mid not in state['added'][access_id]:
                state['added'][access_id].append(mid)
        _save_state(boundary, state)
        stats['added'].append({
            'access_id': access_id, 'provider_id': target['provider_id'],
            'models': added_ids, 'model_routing_revision': revision,
        })
        logger.info('[CatalogSync] %s gained %d model(s): %s',
                    target['display_name'], len(added_ids), added_ids)
        audit_log('provider_catalog_synced', provider_access_id=access_id,
                  provider_id=target['provider_id'], models=added_ids,
                  owner_user_id=boundary.owner_user_id, model_routing_revision=revision)
        document = repository.get(boundary).document

    if stats['added']:
        try:
            from .health_local import _rebuild_dispatcher_slots
            _rebuild_dispatcher_slots()
        except Exception as e:
            logger.error('[CatalogSync] slot rebuild failed: %s', e, exc_info=True)
    return stats


def import_listed_models(boundary: OwnerBoundary, repository, provider_id: str,
                         *, discover=None) -> dict:
    authority = repository.get(boundary)
    document = authority.document
    access_ids = {
        row.get('provider_access_id')
        for row in document.get('provider_accesses') or []
        if isinstance(row, dict) and row.get('provider_id') == provider_id
    }
    if not access_ids:
        raise ModelRoutingError('provider not found', kind='provider_not_found', field='provider_id')
    targets = [t for t in _eligible_targets(document) if t['access_id'] in access_ids]
    if not targets:
        raise ModelRoutingError(
            'this provider has no enabled remote connection with a saved API key to list models from',
            kind='provider_listing_unavailable')

    state = _load_state(boundary)
    listed: set[str] = set()
    added: list[str] = []
    revision = authority.revision
    for target in targets:
        access_id = target['access_id']
        api_key = _resolve_api_key(repository, boundary, target['secret_reference'])
        if not api_key:
            continue
        models = (discover(target['base_url'], api_key) if discover else
                  discover_models(target['base_url'], api_key, timeout=_DISCOVER_TIMEOUT,
                                  protocol=target['protocol'], extra_headers=target['extra_headers']))
        from lib.model_info.catalog_supply import eligible_catalog_rows
        raw = [row for row in models or []
               if isinstance(row, dict) and str(row.get('model_id') or '').strip()]
        rows = eligible_catalog_rows(raw)
        eligible_ids = {str(row['model_id']).strip() for row in rows}
        listed.update(eligible_ids)
        withdrawn = _withdraw_ineligible_synced(repository, boundary, access_id, {
            str(row['model_id']).strip() for row in raw
            if str(row['model_id']).strip() not in eligible_ids})
        adopted = _adopt_declared_display_names(repository, boundary, access_id, rows)
        if withdrawn or adopted:
            authority = repository.get(boundary)
            document = authority.document
            revision = authority.revision
        known = _known_model_ids(document, access_id)
        new_models = [row for row in rows if str(row['model_id']).strip() not in known]
        if not new_models:
            continue
        _count, revision = _append_synced_models(repository, boundary, target, new_models)
        added_ids = sorted({str(row['model_id']).strip() for row in new_models})
        added.extend(added_ids)
        ledger = state['added'].setdefault(access_id, [])
        ledger.extend(mid for mid in added_ids if mid not in ledger)
        if access_id in state['dismissed']:
            state['dismissed'][access_id] = [
                mid for mid in state['dismissed'][access_id] if mid not in added_ids]
        document = repository.get(boundary).document
    if not listed:
        raise ModelRoutingError(
            'the provider listed no models; check its API key and endpoint',
            kind='provider_listing_empty')
    if added:
        _save_state(boundary, state)
        audit_log('provider_listed_models_imported', provider_id=provider_id, models=len(added),
                  owner_user_id=boundary.owner_user_id, model_routing_revision=revision)
    return {'listed_model_count': len(listed), 'added_model_count': len(added), 'revision': revision}


def _inactive_poll_stats(reason: str) -> dict:
    return {reason: True, 'scheduled': False, 'next_poll_s': None}


def poll_if_due(*, now: float | None = None, discover=None,
                boundary=None, repository=None) -> dict:
    global _next_sync_at, _force_sync
    if _disabled():
        return _inactive_poll_stats('disabled')
    clock_now = time.monotonic() if now is None else float(now)
    with _schedule_lock:
        if not _runtime_enabled:
            return _inactive_poll_stats('stopped')
        if _next_sync_at is None:
            _next_sync_at = clock_now + _BOOT_DELAY
        if clock_now < _next_sync_at and not _force_sync:
            return {'scheduled': False, 'next_poll_s': _next_sync_at - clock_now}
        _force_sync = False
        _next_sync_at = clock_now + _SYNC_INTERVAL

    stats = sweep_once(discover=discover, boundary=boundary, repository=repository)
    stats['scheduled'] = True
    stats['next_poll_s'] = _SYNC_INTERVAL
    return stats


def trigger_provider_catalog_sync() -> bool:
    global _next_sync_at, _force_sync, _schedule_generation
    if _disabled():
        return False
    with _schedule_lock:
        if not _runtime_enabled:
            return False
        _schedule_generation += 1
        _force_sync = True
        _next_sync_at = 0.0
    try:
        from .health_local import wake_local_health_checker
        return wake_local_health_checker()
    except Exception as exc:
        logger.debug('[CatalogSync] shared-monitor wake failed: %s', exc)
        return False


def start_provider_catalog_sync() -> bool:
    global _runtime_enabled, _next_sync_at, _force_sync, _schedule_generation
    if _disabled():
        logger.info('[CatalogSync] disabled via TOFU_MODEL_CATALOG_SYNC=0')
        return False
    if _runtime_context() is None:
        logger.info('[CatalogSync] disabled outside personal mode')
        return False
    with _schedule_lock:
        was_enabled = _runtime_enabled
        _runtime_enabled = True
        _schedule_generation += 1
        _force_sync = False
        _next_sync_at = time.monotonic() + _BOOT_DELAY
    from .health_local import start_local_health_checker, wake_local_health_checker
    started = start_local_health_checker()
    wake_local_health_checker()
    return bool(started or not was_enabled)


def stop_provider_catalog_sync() -> bool:
    global _runtime_enabled, _next_sync_at, _force_sync, _schedule_generation
    with _schedule_lock:
        _runtime_enabled = False
        _schedule_generation += 1
        _force_sync = False
        _next_sync_at = None
    _failure_counts.clear()
    try:
        from .health_local import wake_local_health_checker
        wake_local_health_checker()
    except Exception as exc:
        logger.debug('[CatalogSync] shared-monitor wake failed: %s', exc)
    return True
