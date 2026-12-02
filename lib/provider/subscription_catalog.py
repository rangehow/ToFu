"""Owner-initiated subscription catalogs and durable cold-start baselines.

Entry points: refresh_subscription_catalog, refresh_subscription_catalogs,
save_last_good, load_last_good and record_probe_catalog. This module stores
only reconstructible provider supply snapshots: exact wire names, observed
capability facts and first-party provenance. It never writes tokens, grants,
registration state or the owner-scoped model-routing authority. Those pass
through the existing provider compiler and repository CAS.
"""
from __future__ import annotations

import copy
import hashlib
import json
from datetime import datetime, timezone
from pathlib import Path
from typing import TYPE_CHECKING

from lib.config_dir import config_path
from lib.json_store import locked_path, read_json, write_json_atomic
from lib.log import get_logger
from lib.model_registration import ModelRegistrationError, normalize_model_entry

if TYPE_CHECKING:
    from lib.model_routing import OwnerBoundary

logger = get_logger(__name__)

SNAPSHOT_VERSION = 1
MAX_CATALOG_ROWS = 2000
_MAX_RESPONSE_BYTES = 4 * 1024 * 1024


def _utc_now() -> str:
    return datetime.now(timezone.utc).isoformat().replace('+00:00', 'Z')


def _boundary_digest(boundary: OwnerBoundary) -> str:
    identity = f'{boundary.owner_user_id}:{boundary.tenant_id}'.encode()
    return hashlib.sha256(identity).hexdigest()


def _snapshot_path(boundary: OwnerBoundary, provider_id: str, *, path: str | None = None) -> str:
    if path is not None:
        return path
    key = hashlib.sha256(provider_id.encode()).hexdigest()
    return config_path('oauth', 'subscription_catalogs',
                       _boundary_digest(boundary), f'{key}.json')


def _normalize_rows(rows) -> list[dict]:
    if not isinstance(rows, list) or not rows or len(rows) > MAX_CATALOG_ROWS:
        raise ValueError('subscription catalog must contain a bounded model list')
    result = {}
    for raw in rows:
        if not isinstance(raw, dict):
            continue
        row = copy.deepcopy(raw)
        model_id = str(row.get('model_id') or row.get('id') or row.get('slug') or '').strip()
        if not model_id or len(model_id) > 240 or any(ord(char) < 32 for char in model_id):
            continue
        row.pop('id', None)
        row.pop('slug', None)
        row['model_id'] = model_id
        if not row.get('capabilities') and not row.get('capabilities_auto'):
            row.pop('capabilities', None)
            row['inherited_model_fields'] = sorted(set(
                row.get('inherited_model_fields', [])) | {'capabilities', 'context_window'})
        try:
            normalized = normalize_model_entry(row)
        except ModelRegistrationError:
            continue
        result[model_id] = normalized
    if not result:
        raise ValueError('subscription catalog has no usable model rows')
    return list(result.values())


def save_last_good(boundary: OwnerBoundary, provider_id: str, rows,
                   *, source: str, path: str | None = None) -> bool:
    """Atomically replace one owner's reconstructible static-login roster."""
    normalized = _normalize_rows(rows)
    payload = {
        'version': SNAPSHOT_VERSION,
        'provider_id': str(provider_id),
        'boundary': {
            'owner_user_id': boundary.owner_user_id,
            'tenant_id': boundary.tenant_id,
        },
        'source': str(source),
        'fetched_at': _utc_now(),
        'models': normalized,
    }
    target = _snapshot_path(boundary, provider_id, path=path)
    Path(target).parent.mkdir(parents=True, exist_ok=True)
    with locked_path(target):
        write_json_atomic(target, payload, mode=0o600)
    return True


def load_last_good(boundary: OwnerBoundary, provider_id: str,
                   *, path: str | None = None) -> list[dict]:
    payload = read_json(_snapshot_path(boundary, provider_id, path=path), default={}) or {}
    if (not isinstance(payload, dict) or payload.get('version') != SNAPSHOT_VERSION
            or payload.get('provider_id') != provider_id
            or payload.get('boundary') != {
                'owner_user_id': boundary.owner_user_id,
                'tenant_id': boundary.tenant_id}):
        return []
    try:
        return _normalize_rows(payload.get('models'))
    except (ValueError, ModelRegistrationError):
        return []


def _provider_endpoint(provider: str) -> tuple[str, str]:
    from lib.oauth.outbound import _MANAGED_SPECS

    spec = _MANAGED_SPECS.get(provider)
    if not spec or not spec.get('base_url'):
        raise ValueError('subscription provider has no first-party models endpoint')
    base_url = str(spec['base_url']).rstrip('/')
    return f'{base_url}/models', base_url


def _provider_response_rows(provider: str, payload) -> list[dict]:
    from lib.oauth.outbound import _MANAGED_SPECS

    items = payload.get('data') or payload.get('models') if isinstance(payload, dict) else None
    if not isinstance(items, list):
        raise ValueError('subscription models response has no model array')
    authored = {row['model_id']: row
                for row in _MANAGED_SPECS.get(provider, {}).get('models') or []}
    rows = []
    for item in items:
        if not isinstance(item, dict):
            continue
        model_id = str(item.get('id') or item.get('model_id') or item.get('slug') or '').strip()
        if not model_id:
            continue
        row = copy.deepcopy(authored.get(model_id, {}))
        if item.get('capabilities'):
            row['capabilities'] = copy.deepcopy(item['capabilities'])
        if item.get('input_modalities'):
            row['capabilities'] = ['text'] + [
                'vision' for modality in item['input_modalities'] if modality == 'image']
        row['model_id'] = model_id
        from lib.model_routing.display_names import resolve_display_name
        row['display_name'] = resolve_display_name(
            model_id, item.get('display_name') or item.get('name'))
        if isinstance(item.get('context_window'), int):
            row['context_window'] = item['context_window']
        rows.append(row)
    return rows


def _fetch_provider_catalog(provider: str, boundary: OwnerBoundary) -> tuple[str, list[dict]]:
    from lib.desktop import egress
    from lib.oauth.codex_catalog import CODEX_CATALOG_TIMEOUT_S
    from lib.oauth.http import http_get
    from lib.oauth.outbound import resolve_oauth_request

    url, _base_url = _provider_endpoint(provider)
    user_id = str(boundary.owner_user_id)
    token, headers, _body = resolve_oauth_request(provider, {}, None, user_id=user_id)
    headers = dict(headers or {})
    headers['Accept'] = 'application/json'
    if provider == 'claude':
        headers['x-api-key'] = token
        headers['anthropic-version'] = '2023-06-01'
        headers.pop('Authorization', None)
    else:
        headers['Authorization'] = f'Bearer {token}'
    route = egress.route_request(url, user_id=user_id)
    if route == 'direct':
        response = http_get(url, headers=headers, timeout=CODEX_CATALOG_TIMEOUT_S,
                            allow_redirects=False)
    else:
        response = egress.egress_http(url, method='GET', headers=headers,
                                      timeout=CODEX_CATALOG_TIMEOUT_S, user_id=user_id,
                                      agent_id=route)
    if response.status_code != 200:
        raise RuntimeError(f'subscription catalog answered HTTP {response.status_code}')
    content = getattr(response, 'content', b'') or b''
    if len(content) > _MAX_RESPONSE_BYTES:
        raise RuntimeError('subscription catalog response exceeded its byte bound')
    return url, _provider_response_rows(provider, response.json())


def refresh_subscription_catalog(boundary: OwnerBoundary, provider: str) -> dict:
    """Settle one provider's authenticated catalog before login/status returns."""
    from lib.oauth.outbound import OAUTH_PROVIDERS, provision_oauth_provider
    from lib.oauth.token_store import load_token

    if provider not in OAUTH_PROVIDERS:
        return {'ok': False, 'skipped': 'unsupported_provider'}
    if not (load_token(provider) or {}).get('access_token'):
        return {'ok': False, 'skipped': 'not_authenticated'}
    if provider == 'codex':
        from lib.oauth.codex_catalog import refresh_codex_subscription_catalog
        result = refresh_codex_subscription_catalog(
            owner_user_id=boundary.owner_user_id, tenant_id=boundary.tenant_id)
        return {'ok': bool(result.get('ok')), **{'provider': provider}}
    try:
        url, rows = _fetch_provider_catalog(provider, boundary)
        save_last_good(boundary, provider, rows, source=url)
        provision_oauth_provider(provider, owner_user_id=boundary.owner_user_id,
                                 tenant_id=boundary.tenant_id)
        return {'ok': True, 'provider': provider, 'models': len(rows)}
    except (ValueError, TypeError, OSError, RuntimeError,
            json.JSONDecodeError, ModelRegistrationError) as exc:
        logger.warning('[SubscriptionCatalog] %s discovery failed (%s)',
                       provider, type(exc).__name__)
        return {'ok': False, 'provider': provider, 'error': str(exc)[:300]}


def refresh_subscription_catalogs(boundary: OwnerBoundary) -> dict:
    """Settle every authenticated subscription from one owner-initiated read."""
    from concurrent.futures import ThreadPoolExecutor
    import contextvars
    from lib.oauth.outbound import OAUTH_PROVIDERS
    from lib.oauth.token_store import load_token

    results = {}
    authenticated = []
    for provider in OAUTH_PROVIDERS:
        if (load_token(provider) or {}).get('access_token'):
            authenticated.append(provider)
        else:
            results[provider] = {'ok': False, 'skipped': 'not_authenticated'}
    if len(authenticated) > 1:
        with ThreadPoolExecutor(max_workers=len(authenticated)) as pool:
            futures = {
                provider: pool.submit(
                    contextvars.copy_context().run,
                    refresh_subscription_catalog, boundary, provider)
                for provider in authenticated
            }
            for provider in authenticated:
                results[provider] = futures[provider].result()
    else:
        for provider in authenticated:
            results[provider] = refresh_subscription_catalog(boundary, provider)
    return {'ok': all(result.get('ok') for result in results.values()
                      if result.get('skipped') != 'not_authenticated'),
            'providers': results}


def _authored_subscription_template(base_url: str) -> dict | None:
    from lib.provider.provider_template_recipes import load_provider_templates

    wanted = base_url.strip().rstrip('/')
    matches = [row for row in load_provider_templates()
               if row.get('category') == 'subscription'
               and str(row.get('base_url') or '').strip().rstrip('/') == wanted
               and isinstance(row.get('subscription'), dict)]
    return matches[0] if len(matches) == 1 else None


def record_probe_catalog(boundary: OwnerBoundary, base_url: str, rows) -> dict:
    """Persist a probed coding-plan roster as the local cold-start template.

    Only rows that *declare* chat supply are written: a plan listing that
    stays silent about ``type``/``api``/plan usage leaves every row unknown,
    and a template built from unknown rows would manufacture chat supply
    (video, image, audio, decision, free-tier) for every later install. An
    undeclared listing therefore leaves the authored template in place.

    The user-tier provider-template layer is global today. The stored boundary
    keeps the snapshot attributable until the picker grows an owner parameter.
    TODO(enterprise): scope this drop-in by owner when that seam exists.
    """
    from lib.model_info.catalog_supply import declares_chat_supply
    from lib.provider.provider_template_recipes import (
        ProviderTemplateRecipeError,
        normalize_provider_template,
    )

    authored = _authored_subscription_template(base_url)
    if authored is None:
        return {'ok': False, 'skipped': 'unknown_subscription_template'}
    declared = [row for row in rows or ()
                if isinstance(row, dict) and declares_chat_supply(row)]
    if not declared:
        logger.info('[SubscriptionCatalog] %s listing declares no chat supply',
                    authored['key'])
        return {'ok': False, 'skipped': 'undeclared_listing'}
    try:
        recipes = _normalize_rows(declared)
        candidate = {
            'recipe_version': authored['recipe_version'],
            'key': authored['key'],
            'name': authored['name'],
            'brand': authored.get('brand', 'generic'),
            'category': 'subscription',
            'catalog_mode': 'curated',
            'base_url': authored['base_url'],
            'subscription': {
                'key_console_url': authored['subscription']['key_console_url'],
            },
            'offering_recipes': recipes,
            'owner_boundary': {
                'owner_user_id': boundary.owner_user_id,
                'tenant_id': boundary.tenant_id,
            },
            'catalog_endpoint': str(base_url).rstrip('/') + '/models',
            'fetched_at': _utc_now(),
        }
        normalized = normalize_provider_template(candidate)
    except (ValueError, KeyError, TypeError, ProviderTemplateRecipeError,
            ModelRegistrationError) as exc:
        logger.warning('[SubscriptionCatalog] invalid probed catalog (%s)',
                       type(exc).__name__)
        return {'ok': False, 'error': str(exc)[:300]}
    path = config_path('provider_templates', f"{authored['key']}.json")
    Path(path).parent.mkdir(parents=True, exist_ok=True)
    with locked_path(path):
        write_json_atomic(path, normalized, mode=0o600)
    return {'ok': True, 'key': authored['key'], 'models': len(recipes)}


__all__ = [
    'MAX_CATALOG_ROWS',
    'SNAPSHOT_VERSION',
    'load_last_good',
    'record_probe_catalog',
    'refresh_subscription_catalog',
    'refresh_subscription_catalogs',
    'save_last_good',
]
