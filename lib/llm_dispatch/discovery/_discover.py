"""lib/llm_dispatch/discovery/_discover.py — /v1/models discovery + pricing enrich (Rust-backed)."""

from __future__ import annotations

import sys
import time
from urllib.parse import urlencode

import requests

from lib.http_transport.client import http_get as _default_http_get
from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import get_logger
from lib.model_info.capability_taxonomy import MODEL_KINDS, model_kind

logger = get_logger(__name__)

_DISCOVER_TIMEOUT = 10


def http_get(*args, **kwargs):
    """Indirection so monkeypatches on ``lib.llm_dispatch.discovery.http_get`` work."""
    pkg = sys.modules.get('lib.llm_dispatch.discovery')
    fn = getattr(pkg, 'http_get', None)
    if fn is not None and fn is not http_get:
        return fn(*args, **kwargs)
    return _default_http_get(*args, **kwargs)


def _fetch_models_json(models_url: str, headers: dict, timeout: int,
                       *, quiet_not_found: bool = False):
    routine_log = logger.debug if quiet_not_found else logger.info
    routine_log('[Discovery] Fetching models from %s', models_url)
    try:
        resp = http_get(models_url, headers=headers, timeout=timeout, allow_redirects=False)
    except requests.Timeout:
        logger.warning('[Discovery] Timeout after %ds: %s', timeout, models_url)
        return None, 'timeout'
    except requests.RequestException as e:
        logger.warning('[Discovery] Request failed for %s: %s', models_url, e)
        return None, 'conn'
    if not resp.ok:
        log = logger.debug if quiet_not_found and resp.status_code == 404 else logger.warning
        log('[Discovery] GET %s returned HTTP %d: %.500s', models_url, resp.status_code, resp.text)
        return None, 'http-%d' % resp.status_code
    try:
        data = resp.json()
    except (ValueError, KeyError) as e:
        logger.warning('[Discovery] Invalid JSON response from %s: %s', models_url, e)
        return None, 'bad-json'
    if not isinstance(data, dict) or not isinstance(data.get('data'), list):
        logger.warning('[Discovery] Unexpected format from %s: data is %s, not list',
                       models_url,
                       type(data.get('data')).__name__ if isinstance(data, dict)
                       else type(data).__name__)
        return None, 'bad-json'
    routine_log('[Discovery] Received %d models from API', len(data['data']))
    return data, None


def _catalog_profile(row: dict) -> dict:
    from lib.model_routing.inference import profile_from_metadata
    metadata = _bridge.call('discovery_catalog_profile_metadata', {'row': row})
    return profile_from_metadata(metadata, source='provider_catalog')


def _supported_endpoint_faces(value) -> list[str]:
    return list(_bridge.call('discovery_supported_endpoint_faces', {'value': value}))


def discover_models(base_url: str, api_key: str,
                    timeout: int = _DISCOVER_TIMEOUT,
                    models_path: str = '',
                    return_effective: bool = False,
                    quiet_not_found: bool = False,
                    protocol: str = 'openai',
                    extra_headers: dict | None = None):
    """Auto-discover models from an OpenAI-compatible or Anthropic /models endpoint."""
    def _ret(models, effective):
        return (models, effective) if return_effective else models

    plan = _bridge.call('url_plan_models', {
        'base_url': str(base_url or ''),
        'models_path': str(models_path or ''),
        'protocol': str(protocol or 'openai'),
    })
    effective_base = str(plan.get('effective_base') or '')
    if not plan.get('ok'):
        return _ret([], effective_base)
    models_url = str(plan['models_url'])

    from lib.byo.byo_egress import EgressDenied, validate_egress_url
    try:
        validate_egress_url(models_url)
    except EgressDenied as e:
        logger.warning('[Discovery] blocked egress to %s: %s', models_url, e)
        return _ret([], effective_base)

    headers = _bridge.call('discovery_build_headers', {
        'protocol': str(protocol or 'openai'),
        'api_key': str(api_key or ''),
        'extra_headers': dict(extra_headers or {}),
    })
    data, err = _fetch_models_json(models_url, headers, timeout, quiet_not_found=quiet_not_found)

    if data is None and err == 'http-404' and not models_path:
        fb = _bridge.call('url_bare_origin_v1_fallback', {
            'effective_base': effective_base,
            'models_path': str(models_path or ''),
        })
        if fb:
            alt_base, alt_url = fb[0], fb[1]
            try:
                validate_egress_url(alt_url)
            except EgressDenied as e:
                logger.warning('[Discovery] /v1 fallback blocked egress to %s: %s', alt_url, e)
                alt_url = ''
            if alt_url:
                data, err = _fetch_models_json(alt_url, headers, timeout, quiet_not_found=quiet_not_found)
                if data is not None:
                    effective_base = alt_base
                    (logger.debug if quiet_not_found else logger.info)(
                        '[Discovery] bare-origin /models 404 — fell back to %s', alt_url)

    if data is None:
        return _ret([], effective_base)
    raw_models = list(data.get('data', []))

    seen_cursors: set[str] = set()
    for _page in range(9):
        if protocol != 'anthropic' or not data.get('has_more'):
            break
        cursor = data.get('last_id')
        if not isinstance(cursor, str) or not cursor or len(cursor) > 256 or cursor in seen_cursors:
            return _ret([], effective_base)
        seen_cursors.add(cursor)
        page_url = models_url + ('&' if '?' in models_url else '?') + urlencode({'after_id': cursor})
        data, err = _fetch_models_json(page_url, headers, timeout, quiet_not_found=quiet_not_found)
        if data is None:
            return _ret([], effective_base)
        raw_models.extend(data['data'])
        if len(raw_models) > 2000:
            return _ret([], effective_base)
    if (protocol == 'anthropic' and data.get('has_more')) or len(raw_models) > 2000:
        return _ret([], effective_base)

    from lib.model_profiles import build_model_profile
    from lib.pricing import pricing_for_model

    parsed_rows = _bridge.call('discovery_parse_model_rows', {'raw_models': raw_models})
    now_ts = int(time.time())
    result = []
    for item in parsed_rows:
        entry = item['entry']
        model_data = item['raw']
        model_id = entry['model_id']
        entry['inference_profile'] = _catalog_profile(model_data)
        declared_profile = model_data.get('capability_profile')
        if isinstance(declared_profile, dict):
            declared_profile = dict(declared_profile)
            declared_profile['evidence'] = 'provider_catalog'
        profile = build_model_profile(
            model_id,
            model_entry={'capability_profile': declared_profile} if declared_profile is not None else None,
        )
        entry['capability_profile'] = {
            'family': profile['family'],
            'quality': profile['quality'],
            'roles': profile['roles'],
            'evidence': profile['evidence'],
            'confidence': profile['confidence'],
            'updated_at': now_ts,
        }
        mp = pricing_for_model(model_id)
        if mp:
            entry['input_price'] = mp.get('input', 0)
            entry['output_price'] = mp.get('output', 0)
        result.append(entry)

    kind_order = {kind['id']: index for index, kind in enumerate(MODEL_KINDS)}
    result.sort(key=lambda m: (kind_order[model_kind(m['capabilities'])], m['model_id']))
    n_cheap = sum(1 for m in result if 'cheap' in m['capabilities'])
    per_kind: dict[str, int] = {}
    for m in result:
        kind = model_kind(m['capabilities'])
        per_kind[kind] = per_kind.get(kind, 0) + 1
    (logger.debug if quiet_not_found else logger.info)(
        '[Discovery] %d usable models (%d cheap) by kind: %s',
        len(result), n_cheap,
        ', '.join(f'{k}={c}' for k, c in sorted(per_kind.items(), key=lambda i: kind_order[i[0]])))
    return _ret(result, effective_base)


def enrich_models_with_pricing(models: list[dict]) -> list[dict]:
    """Fetch pricing from OpenRouter and update billable prices + tier tags via Rust."""
    try:
        resp = http_get(
            'https://openrouter.ai/api/v1/models',
            timeout=20,
            headers={'User-Agent': 'Tofu/1.0'},
        )
        if not resp.ok:
            logger.debug('[Discovery] OpenRouter pricing fetch failed: HTTP %d', resp.status_code)
            return models
        or_models = resp.json().get('data', [])
        if not isinstance(or_models, list):
            return models
        matched = _bridge.call('discovery_match_openrouter_pricing', {
            'models': models,
            'or_models': or_models,
        })
        updated_models = matched.get('models') or []
        for orig, upd in zip(models, updated_models):
            orig.clear()
            orig.update(upd)
        from lib.llm_dispatch.config import reevaluate_pricing_tags
        reevaluate_pricing_tags(models, log_prefix='openrouter-enrich')
        logger.info('[Discovery] Enriched %d/%d models with OpenRouter pricing',
                    int(matched.get('updated') or 0), len(models))
    except Exception as e:
        logger.warning('[Discovery] OpenRouter pricing enrichment failed: %s', e)
    return models
