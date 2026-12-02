"""Dynamic ChatGPT subscription model catalogue.

Pure model normalization, registration evidence evaluation, catalog status
projection, and refresh backoff scheduling execute in pure Rust via
``packages/tofu-oauth``. This module owns HTTP fetching, on-disk caching,
and the background refresher thread.
"""

from __future__ import annotations

import threading
import time
from dataclasses import dataclass
from datetime import datetime, timezone
from typing import TYPE_CHECKING
from urllib.parse import urlencode

from lib.config_dir import config_path
from lib.json_store import locked_path, read_json, write_json_atomic
from lib.log import get_logger
from lib.oauth._rust_bridge import call as call_rust
from lib.oauth.codex_version import codex_client_version

if TYPE_CHECKING:
    from lib.model_routing import OwnerBoundary

logger = get_logger(__name__)

CODEX_CATALOG_TTL_S = 3600
CODEX_CATALOG_REFRESH_INTERVAL_S = 180
CODEX_CATALOG_MAX_REFRESH_INTERVAL_S = 3600
CODEX_CATALOG_TIMEOUT_S = 5
CODEX_REGISTRATION_RETRY_INTERVAL_S = 3600
CODEX_REGISTRATION_MAX_RUNTIME_S = 90

_CACHE_SCHEMA_VERSION = 1
_MAX_RESPONSE_BYTES = 4 * 1024 * 1024

_refresh_lock = threading.Lock()
_state_lock = threading.Lock()
_refresh_wake = threading.Event()
_worker_stop = threading.Event()
_worker_thread = None
_worker_started = False
_last_error = ''

_staged_catalog = threading.local()
_pending_catalog: dict | None = None


def _cache_path() -> str:
    return config_path('oauth', 'codex_models_cache.json')


def _utc_now() -> str:
    return datetime.now(timezone.utc).isoformat().replace('+00:00', 'Z')


def _account_fingerprint(stored: dict | None = None) -> str:
    if stored is None:
        from lib.oauth.token_store import load_token
        stored = load_token('codex') or {}
    from lib.oauth.codex import account_fingerprint

    return account_fingerprint((stored or {}).get('account_id'))[:16]


def _normalise_models(payload: dict) -> list[dict]:
    """Validate and retain the model fields consumed by Tofu's projection."""
    return call_rust('normalise_codex_models', {'payload': payload}, sanitize=True)


def _read_cache(*, current_account: bool = True) -> dict:
    cached = read_json(_cache_path(), default={}) or {}
    if cached.get('schema_version') != _CACHE_SCHEMA_VERSION:
        return {}
    account_degraded = False
    if current_account:
        wanted = _account_fingerprint()
        cached_account = str(cached.get('account_fingerprint') or '')
        if wanted and cached_account and wanted != cached_account:
            return {}
        if not wanted and cached_account:
            account_degraded = True
    try:
        models = _normalise_models(cached)
    except ValueError as exc:
        logger.debug('[CodexCatalog] cached model catalogue invalid: %s', exc)
        return {}
    out = dict(cached)
    out['models'] = models
    out['client_version_stale'] = (
        cached.get('client_version') != codex_client_version())
    if account_degraded:
        out['account_degraded'] = True
    return out


def _cache_age(cache: dict) -> float:
    try:
        return max(0.0, time.time() - float(cache.get('fetched_at_unix')))
    except (TypeError, ValueError) as exc:
        logger.debug('[CodexCatalog] invalid cache timestamp: %s', exc)
        return float('inf')


def _provider_models(rows: list[dict]) -> list[dict]:
    from lib.model_routing.inference import profile_from_metadata
    models = []
    for row in rows:
        modalities = set(row.get('input_modalities') or [])
        levels = [x.get('effort') for x in
                  (row.get('supported_reasoning_levels') or [])
                  if isinstance(x, dict) and x.get('effort')]
        capabilities = ['text']
        if 'image' in modalities:
            capabilities.append('vision')
        if levels:
            capabilities.append('thinking')

        profile_metadata = dict(row)
        if levels:
            profile_metadata['thinking_format'] = 'reasoning_effort'
        if levels and row.get('default_reasoning_level') not in levels:
            profile_metadata.pop('default_reasoning_level', None)
        models.append({
            'model_id': row['slug'],
            'display_name': row.get('display_name') or row['slug'],
            'description': row.get('description') or '',
            'capabilities': capabilities,
            'thinking_default': bool(levels),
            'catalog_visibility': row.get('visibility') or 'hide',
            'catalog_priority': row.get('priority', 0),
            'supported_in_api': bool(row.get('supported_in_api', False)),
            'default_reasoning_level': row.get('default_reasoning_level') or '',
            'supported_reasoning_levels': levels,
            'inference_profile': profile_from_metadata(profile_metadata, source='provider_catalog'),
        })
        if 'context_window' in row:
            models[-1]['context_window'] = row['context_window']
        models[-1]['inherited_model_fields'] = list(row.get('inherited_model_fields',
            [] if 'context_window' in row else ['context_window']))
    return models


def cached_codex_provider_models() -> list[dict]:
    """Return the admitted catalog, except to the provisioning thread."""
    staged = getattr(_staged_catalog, 'rows', None)
    if staged is not None:
        return _provider_models(staged)
    cached = _read_cache()
    return _provider_models(cached.get('models') or []) if cached else []


@dataclass(frozen=True, slots=True)
class CodexRegistrationEvidence:
    """One successful live catalog response joined to its exact bearer."""

    boundary: OwnerBoundary
    observed_revision: int
    account_fingerprint: str
    wires: frozenset[str]
    visible_wires: frozenset[str]


@dataclass(frozen=True, slots=True)
class _CatalogFetch:
    rows: list[dict]
    etag: str
    not_modified: bool
    account_fingerprint: str = ''
    evidence: CodexRegistrationEvidence | None = None


def _registration_evidence(payload, rows, fingerprint, boundary, observed_revision):
    ev = call_rust('evaluate_registration_evidence', {
        'payload': payload,
        'rows': rows,
        'fingerprint': fingerprint or '',
    }, sanitize=True)
    if ev is None:
        return None
    return CodexRegistrationEvidence(
        boundary,
        observed_revision,
        ev['account_fingerprint'],
        frozenset(ev['wires']),
        frozenset(ev['visible_wires']),
    )


def _registration_owner_supported(boundary) -> bool:
    from lib.identity import PERSONAL_USER_ID
    from runtime_guards import load_deployment_configuration

    return (boundary is not None and boundary.owner_user_id == PERSONAL_USER_ID
            and not boundary.tenant_id and load_deployment_configuration().mode == 'personal')


def fetch_codex_registration_evidence(boundary, *, expected_revision: int) -> CodexRegistrationEvidence | None:
    """Fetch unconditional owner-bound evidence; never read the display cache."""
    if not _registration_owner_supported(boundary):
        return None
    return _fetch_catalog({}, user_id=str(boundary.owner_user_id), boundary=boundary,
                          observed_revision=expected_revision).evidence


def staged_codex_registration_evidence() -> CodexRegistrationEvidence | None:
    """Fresh evidence exists only inside synchronous admission, never cache reads."""
    return getattr(_staged_catalog, 'evidence', None)


def _header(headers: dict, name: str) -> str:
    wanted = name.lower()
    for key, value in (headers or {}).items():
        if str(key).lower() == wanted:
            return str(value or '')
    return ''


def _fetch_catalog(cache: dict, *, user_id: str = '',
                   client_version: str | None = None, boundary=None,
                   observed_revision: int | None = None, account_binding=None,
                   account_repository=None) -> _CatalogFetch:
    from lib.oauth.codex import CODEX_OAUTH_CONFIG, account_fingerprint, codex_access_token_account_id
    from lib.oauth.outbound import resolve_oauth_request
    from lib.desktop import egress as _eg

    endpoint = f"{CODEX_OAUTH_CONFIG['api_base'].rstrip('/')}/models"
    route = None
    if account_binding is not None:
        if boundary != account_binding.boundary or user_id != str(account_binding.boundary.owner_user_id):
            raise RuntimeError('Codex catalog account scope mismatch')
        route = _eg.require_server_egress(endpoint, user_id=user_id)

    token, headers, _body = resolve_oauth_request(
        'codex', {}, None, user_id=user_id,
        **({'account_binding': account_binding, 'account_repository': account_repository}
           if account_binding is not None else {}))
    account_id = _header(headers, 'chatgpt-account-id')
    fingerprint = _account_fingerprint({'account_id': account_id})
    headers['Authorization'] = f'Bearer {token}'
    headers['Accept'] = 'application/json'
    client_version = client_version or codex_client_version()
    version_matches = cache.get('client_version') == client_version
    revalidate = bool(cache.get('etag') and version_matches and fingerprint
                      and cache.get('account_fingerprint') == fingerprint)
    if revalidate:
        headers['If-None-Match'] = str(cache['etag'])

    query = urlencode({'client_version': client_version})
    url = f'{endpoint}?{query}'
    if route is None:
        route = _eg.route_request(url, user_id=user_id)
    if route == 'direct':
        from lib.oauth.http import http_get
        from contextlib import nullcontext
        from lib.http_transport.outbound import current_wire_send_authority, wire_send_authority
        from lib.oauth.accounts import SubscriptionAccounts

        scope = nullcontext()
        if account_binding is not None:
            accounts = SubscriptionAccounts(account_repository)
            parent_guard = current_wire_send_authority()

            def check_generation():
                if parent_guard is not None:
                    parent_guard()
                accounts.revalidate(account_binding)

            scope = wire_send_authority(check_generation)
        with scope:
            response = http_get(url, headers=headers,
                                timeout=CODEX_CATALOG_TIMEOUT_S, allow_redirects=False)
    else:
        response = _eg.egress_http(
            url, method='GET', headers=headers,
            timeout=CODEX_CATALOG_TIMEOUT_S, user_id=user_id,
            agent_id=route)

    if response.status_code == 304:
        if not cache.get('models') or not revalidate:
            raise RuntimeError(
                'Codex catalogue returned 304 without a matching client-version cache')
        return _CatalogFetch(list(cache['models']), cache['etag'], True, fingerprint)
    if response.status_code != 200:
        raise RuntimeError(
            f'Codex catalogue request failed with HTTP {response.status_code}')
    content = getattr(response, 'content', b'') or b''
    if len(content) > _MAX_RESPONSE_BYTES:
        raise RuntimeError('Codex catalogue response exceeded 4 MiB')
    payload = response.json()
    rows = _normalise_models(payload)
    evidence = None
    if (route == 'direct' and observed_revision is not None
            and (_registration_owner_supported(boundary) or (account_binding is not None
                and account_binding.boundary == boundary)) and user_id == str(boundary.owner_user_id)):
        if account_id and codex_access_token_account_id(token) == account_id:
            evidence = _registration_evidence(
                payload, rows, account_fingerprint(account_id), boundary, observed_revision)
    return _CatalogFetch(rows, _header(getattr(response, 'headers', {}), 'etag'),
                         False, fingerprint, evidence)


def _write_cache(rows: list[dict], etag: str, account_fingerprint: str,
                 *, client_version: str | None = None) -> dict:
    cached = {
        'schema_version': _CACHE_SCHEMA_VERSION,
        'fetched_at': _utc_now(),
        'fetched_at_unix': time.time(),
        'etag': etag or '',
        'client_version': client_version or codex_client_version(),
        'account_fingerprint': account_fingerprint,
        'models': rows,
    }
    path = _cache_path()
    with locked_path(path):
        write_json_atomic(path, cached, mode=0o600)
    return cached


def _provision_from_best_available(*, boundary=None) -> bool:
    from lib.oauth.outbound import provision_oauth_provider
    if boundary is None:
        return provision_oauth_provider('codex')
    return provision_oauth_provider(
        'codex', owner_user_id=boundary.owner_user_id, tenant_id=boundary.tenant_id)


def _admit_catalog(rows: list[dict], etag: str, fingerprint: str,
                   *, client_version: str, boundary=None, evidence=None) -> bool:
    """Publish fetched rows only after strict model-routing admission."""
    from lib.oauth.token_store import load_token

    if not fingerprint or _account_fingerprint(load_token('codex') or {}) != fingerprint:
        raise RuntimeError('Codex account changed during catalog admission')
    _staged_catalog.rows = rows
    _staged_catalog.evidence = evidence
    try:
        changed = _provision_from_best_available(boundary=boundary)
    finally:
        del _staged_catalog.rows
        del _staged_catalog.evidence
    if _account_fingerprint(load_token('codex') or {}) != fingerprint:
        raise RuntimeError('Codex account changed during catalog admission')
    _write_cache(rows, etag, fingerprint, client_version=client_version)
    return changed


def _refresh_access_token_if_due(stored: dict, *, user_id: str) -> None:
    """Keep an idle subscription alive; never attempt terminal re-login."""
    from lib.oauth.codex import _TOKEN_REFRESH_BUFFER, codex_get_valid_token

    if not stored.get('refresh_token') or stored.get('refresh_invalidated_at'):
        return
    expires_at = call_rust('safe_expiry_f64', {'value': stored.get('expire')})
    if expires_at > 0 and (expires_at - time.time() <= _TOKEN_REFRESH_BUFFER):
        codex_get_valid_token(user_id=user_id)


def _registration_authority(boundary):
    if not _registration_owner_supported(boundary):
        return None
    from lib.model_routing import ModelRoutingRepository

    return ModelRoutingRepository().get(boundary)


def _registration_requires_catalog(authority, cache, token):
    if authority is None:
        return False
    from lib.oauth.codex import account_fingerprint

    return bool(call_rust('registration_requires_catalog', {
        'document': authority.document,
        'cache_models': list(cache.get('models') or ()),
        'fingerprint': account_fingerprint(token.get('account_id')),
    }))


def refresh_codex_model_catalog(*, force: bool = False,
                                user_id: str = '', boundary=None,
                                require_full_response: bool = False) -> dict:
    """Refresh once, preserving the last good cache on every failure."""
    from lib.oauth.token_store import load_token

    if boundary is not None:
        user_id = str(boundary.owner_user_id)
    stored = load_token('codex') or {}
    if not stored.get('access_token'):
        return {
            'ok': False,
            'skipped': 'not_authenticated',
            'catalog_changed': False,
        }

    with _refresh_lock:
        global _pending_catalog
        cache = _read_cache()
        _refresh_access_token_if_due(stored, user_id=user_id)
        current = load_token('codex') or {}
        fingerprint = _account_fingerprint(current)
        if (not current.get('access_token') or
                (_account_fingerprint(stored) and
                 fingerprint != _account_fingerprint(stored))):
            return {'ok': False, 'skipped': 'not_authenticated',
                    'catalog_changed': False}
        if (_pending_catalog is not None and
                (not fingerprint or _pending_catalog['fingerprint'] != fingerprint
                 or _pending_catalog['cache_path'] != _cache_path())):
            _pending_catalog = None
        try:
            if _pending_catalog is not None and not require_full_response:
                rows = _pending_catalog['rows']
                etag = _pending_catalog['etag']
                changed = _admit_catalog(
                    rows, etag, fingerprint, boundary=boundary,
                    client_version=_pending_catalog['client_version'])
                _pending_catalog = None
                catalog_changed = rows != list(cache.get('models') or [])
                not_modified = False
            elif (cache and not force and not require_full_response
                  and not cache.get('client_version_stale')
                  and _cache_age(cache) <= CODEX_CATALOG_TTL_S):
                changed = _provision_from_best_available(boundary=boundary)
                return dict(codex_catalog_status(), ok=True, changed=changed,
                            not_modified=True, catalog_changed=False)
            else:
                previous_rows = list(cache.get('models') or [])
                client_version = codex_client_version()
                authority = _registration_authority(boundary)
                validate_cache = (not require_full_response
                                  and not _registration_requires_catalog(authority, cache, current))
                fetched = _fetch_catalog(
                    cache if validate_cache else {}, user_id=user_id,
                    client_version=client_version, boundary=boundary,
                    observed_revision=authority.revision if authority is not None else None)
                rows, etag, not_modified = fetched.rows, fetched.etag, fetched.not_modified
                catalog_changed = rows != previous_rows
                latest = load_token('codex') or {}
                if (not latest.get('access_token')
                        or _account_fingerprint(latest) != fingerprint
                        or (fetched.account_fingerprint and fetched.account_fingerprint != fingerprint)):
                    return {'ok': False, 'skipped': 'not_authenticated',
                            'catalog_changed': False}
                try:
                    changed = _admit_catalog(
                        rows, etag, fingerprint, client_version=client_version,
                        boundary=boundary, evidence=fetched.evidence)
                    _pending_catalog = None
                except Exception:
                    if (fingerprint and _account_fingerprint(
                            load_token('codex') or {}) == fingerprint):
                        _pending_catalog = {'rows': rows, 'etag': etag,
                                            'fingerprint': fingerprint,
                                            'client_version': client_version,
                                            'cache_path': _cache_path()}
                    raise
            with _state_lock:
                global _last_error
                _last_error = ''
            if boundary is not None:
                try:
                    from lib.oauth.codex import CODEX_OAUTH_CONFIG
                    from lib.provider.subscription_catalog import save_last_good
                    source = CODEX_OAUTH_CONFIG['api_base'].rstrip('/') + '/models'
                    save_last_good(boundary, 'codex', _provider_models(rows),
                                   source=source, path=_cache_path() + '.static.json')
                except (ValueError, TypeError, OSError, RuntimeError) as catalog_exc:
                    logger.warning('[CodexCatalog] static baseline write failed (%s)',
                                   type(catalog_exc).__name__)
            log = logger.info if catalog_changed else logger.debug
            log('[CodexCatalog] %s %d models%s',
                'updated' if catalog_changed else 'revalidated', len(rows),
                ' (HTTP 304)' if not_modified else '')
            return dict(codex_catalog_status(), ok=True, changed=changed,
                        not_modified=not_modified,
                        catalog_changed=catalog_changed)
        except Exception as exc:
            with _state_lock:
                _last_error = str(exc)[:300]
            if _pending_catalog is None:
                try:
                    _provision_from_best_available(boundary=boundary)
                except Exception as provision_exc:
                    logger.warning('[CodexCatalog] fallback provision failed: %s',
                                   provision_exc)
            logger.warning('[CodexCatalog] refresh failed; keeping last good '
                           'catalogue: %s', exc)
            return dict(codex_catalog_status(), ok=False,
                        error=str(exc)[:300], catalog_changed=False)


def codex_catalog_status() -> dict:
    cache = _read_cache()
    with _state_lock:
        error = _last_error
    return call_rust('codex_catalog_status', {
        'cache': cache,
        'now': time.time(),
        'last_error': error,
    }, sanitize=True)


def _next_refresh_interval(
    current: float,
    result: dict,
    *,
    explicit_wake: bool = False,
) -> float:
    """Back off stable/error polling; recover fast after a real change."""
    return float(call_rust('next_refresh_interval', {
        'current': float(current),
        'result': result if isinstance(result, dict) else {},
        'explicit_wake': bool(explicit_wake),
    }))


def _token_refresh_poll_interval(interval: float) -> float:
    """Wake the existing worker before token expiry, even after stable 304s."""
    from lib.oauth.token_store import load_token

    stored = load_token('codex') or {}
    return float(call_rust('token_refresh_poll_interval', {
        'interval': float(interval),
        'stored': stored,
        'now': time.time(),
    }, sanitize=True))


def _research_registrations(boundary) -> dict:
    """Run bounded metadata research in the existing worker, outside its lock."""
    from lib.model_catalog.registration_research import run_registration_research
    from lib.model_routing import ModelRoutingRepository

    fingerprint = _account_fingerprint()
    if not fingerprint or _worker_stop.is_set():
        return {'status': 'skipped'}
    try:
        report = run_registration_research(
            ModelRoutingRepository(), boundary, provider_id='oauth_codex',
            deadline=time.monotonic() + CODEX_REGISTRATION_MAX_RUNTIME_S,
            cancelled=lambda: (_worker_stop.is_set()
                               or _account_fingerprint() != fingerprint))
        logger.debug('[CodexCatalog] registration research: %s', report)
        return report
    except Exception as exc:
        logger.warning('[CodexCatalog] registration research unavailable (%s)', type(exc).__name__)
        return {'status': 'unavailable'}


def _worker_loop(*, force_initial: bool = False, boundary=None,
                 discover_shared_login: bool = False) -> None:
    global _worker_started, _worker_thread
    interval = float(CODEX_CATALOG_REFRESH_INTERVAL_S)
    next_research = 0.0

    def research_if_due(result):
        nonlocal next_research
        if (boundary is not None and result.get('ok') and not _worker_stop.is_set()
                and (result.get('catalog_changed') or time.monotonic() >= next_research)):
            report = _research_registrations(boundary)
            if report.get('ready') and not _worker_stop.is_set():
                refresh_codex_model_catalog(boundary=boundary, require_full_response=True)
            if report.get('status') != 'busy':
                next_research = time.monotonic() + CODEX_REGISTRATION_RETRY_INTERVAL_S
    try:
        if _worker_stop.is_set():
            return
        if discover_shared_login:
            from lib.oauth.codex_shared_login import reconcile_shared_login
            try:
                reconcile_shared_login(owner_user_id=boundary.owner_user_id)
            except Exception as exc:
                logger.warning('[CodexCatalog] shared login discovery failed (%s)', type(exc).__name__)
        if _worker_stop.is_set():
            return
        result = refresh_codex_model_catalog(force=force_initial, boundary=boundary)
        if result.get('skipped') == 'not_authenticated':
            return
        research_if_due(result)
        interval = _next_refresh_interval(interval, result)
        while not _worker_stop.is_set():
            explicit_wake = _refresh_wake.wait(
                _token_refresh_poll_interval(interval))
            _refresh_wake.clear()
            if _worker_stop.is_set():
                break
            result = refresh_codex_model_catalog(force=True, boundary=boundary)
            if result.get('skipped') == 'not_authenticated':
                break
            research_if_due(result)
            interval = _next_refresh_interval(
                interval, result, explicit_wake=explicit_wake)
    finally:
        current = threading.current_thread()
        with _state_lock:
            if _worker_thread is current:
                _worker_thread = None
                _worker_started = False


def start_codex_catalog_refresher(*, force_initial: bool = False,
                                  discover_shared_login: bool = False,
                                  owner_user_id: int | None = None,
                                  tenant_id: str | None = None) -> bool:
    """Arm one owned refresher; resolve optional shared login on that worker."""
    global _worker_started, _worker_thread
    from lib.oauth.outbound import _oauth_owner_boundary
    boundary = _oauth_owner_boundary(owner_user_id, tenant_id)
    with _state_lock:
        if _worker_thread is not None and _worker_thread.is_alive():
            return False
        _worker_started = True
        _worker_stop.clear()
        _refresh_wake.clear()
        _worker_thread = threading.Thread(
            target=_worker_loop, kwargs={'force_initial': force_initial, 'boundary': boundary,
                                        'discover_shared_login': discover_shared_login},
            daemon=True,
            name='codex-model-catalog-refresher')
        _worker_thread.start()
    return True


def refresh_codex_subscription_catalog(*, owner_user_id: int,
                                      tenant_id: str | None = None) -> dict:
    """Settle one owner-initiated catalog discovery before its response."""
    from lib.model_routing import OwnerBoundary

    boundary = OwnerBoundary.create(owner_user_id, tenant_id)
    result = refresh_codex_model_catalog(force=True, boundary=boundary)
    if result.get('skipped') != 'not_authenticated':
        start_codex_catalog_refresher(owner_user_id=owner_user_id,
                                     tenant_id=tenant_id)
    return result


def forget_pending_codex_catalog() -> None:
    """Forget unadmitted rows after an explicit logout (not transient loss)."""
    global _pending_catalog
    with _refresh_lock:
        _pending_catalog = None


def stop_codex_catalog_refresher(timeout: float = 2.0) -> bool:
    """Wake, signal and bounded-join the Codex catalogue refresher."""
    global _worker_started, _worker_thread
    with _state_lock:
        _worker_stop.set()
        _refresh_wake.set()
        thread = _worker_thread
    if thread is None:
        return True
    try:
        wait_seconds = max(0.0, float(timeout))
    except (TypeError, ValueError, OverflowError) as exc:
        logger.debug('[CodexCatalog] invalid stop timeout; using 2.0: %s', exc)
        wait_seconds = 2.0
    if thread is not threading.current_thread():
        thread.join(timeout=wait_seconds)
    if thread.is_alive():
        return False
    with _state_lock:
        if _worker_thread is thread:
            _worker_thread = None
            _worker_started = False
    return True


def trigger_codex_catalog_refresh() -> None:
    """Request an immediate non-blocking refresh after a successful login."""
    with _state_lock:
        if _worker_thread is not None and _worker_thread.is_alive():
            _refresh_wake.set()
            return
    if start_codex_catalog_refresher(force_initial=True):
        return
    with _state_lock:
        if _worker_thread is not None and _worker_thread.is_alive():
            _refresh_wake.set()


__all__ = [
    'CODEX_CATALOG_TTL_S',
    'CODEX_CATALOG_REFRESH_INTERVAL_S',
    'CODEX_CATALOG_MAX_REFRESH_INTERVAL_S',
    'cached_codex_provider_models',
    'codex_catalog_status',
    'refresh_codex_model_catalog',
    'start_codex_catalog_refresher',
    'stop_codex_catalog_refresher',
    'forget_pending_codex_catalog',
    'refresh_codex_subscription_catalog',
    'trigger_codex_catalog_refresh',
]
