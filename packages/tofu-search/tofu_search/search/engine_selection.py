"""Explicit engine selection and native source authority for one search call.

Entry: select_engines. Provider objects and engine callables are borrowed from
the request-bound orchestrator. This owner validates selection before any worker
pool starts; it never broadens an explicit selection to generic fallback.
"""
from importlib import import_module
from dataclasses import dataclass

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.log import get_logger
from tofu_search.providers import normalize_site_search_results

logger = get_logger(__name__)


class EngineSelectionError(ValueError):
    def __init__(self, reason, detail):
        super().__init__(detail)
        self.reason = reason
        self.detail = detail


@dataclass(frozen=True)
class EngineSelection:
    specs: tuple
    names: frozenset
    deferred_names: frozenset
    allow_free_recovery: bool


def select_engines(query, engines, freshness, *, web_engines, site_provider,
                   native_search_available, native_search, config, gateway_search,
                   gateway_tag_prefix):
    """Validate source authority and select initial and deferred engine waves (Rust-backed)."""
    requested = None if engines is None else [str(tag) for tag in engines]
    native_requested = requested is not None and any(
        tag == 'Xiaohongshu' or tag.startswith('Site:') for tag in requested)
    # Reject native web-operator/freshness conflicts before any site discovery.
    if native_requested:
        pre = _rb.call('engine_ops', {
            'action': 'plan_engine_selection',
            'query': str(query or ''),
            'requested': requested,
            'freshness': str(freshness or ''),
            'free_engine_names': [],
            'gateway_tags': [],
            'site_tags': [t for t in requested if t.startswith('Site:')],
            'xhs_available': True,
            'free_policy': 'fallback',
        })
        if not pre.get('ok') and pre.get('reason') == 'unsupported_site_query':
            raise EngineSelectionError(pre['reason'], pre['detail'])

    free_engine_names = [tag for tag, _fn, _limit in web_engines]
    gateway_engine_specs = []
    gateway_tags = []
    seen_api_tags = set()
    if (str(getattr(config, 'gateway_url', '') or '').strip()
            and str(getattr(config, 'gateway_api_key', '') or '').strip()):
        for source_id in dict.fromkeys(
                str(s).strip() for s in getattr(config, 'gateway_sources', None) or ()):
            if not source_id:
                continue

            def _gateway_search(q, n=10, fresh='', *, _sid=source_id):
                return gateway_search(_sid, q, n, fresh)

            tag = gateway_tag_prefix + source_id
            gateway_engine_specs.append((tag, _gateway_search, 10))
            seen_api_tags.add(tag)
            gateway_tags.append(tag)
    _gw_mod = import_module('tofu_search.search.engines.gateway')
    for provider_name, _api_key in _gw_mod.configured_byok_providers(config):
        tag = gateway_tag_prefix + provider_name
        if tag in seen_api_tags:
            continue

        def _byok_search(q, n=10, fresh='', *, _pname=provider_name, _mod=_gw_mod):
            return _mod.search_byok_provider(_pname, q, n, fresh)

        gateway_engine_specs.append((tag, _byok_search, 10))
        seen_api_tags.add(tag)
        gateway_tags.append(tag)

    free_policy = str(getattr(config, 'free_engines', 'fallback') or 'fallback').strip().lower()
    site_engine_specs = []
    site_tags = []
    if site_provider is not None and requested and any(
            tag.startswith('Site:') for tag in requested):
        try:
            site_sources = site_provider.list_sources() or []
        except Exception as exc:
            logger.warning('[Search] site-search source discovery failed: %s', exc)
            site_sources = []
        for source in site_sources:
            if isinstance(source, str):
                source = {'id': source, 'name': source}
            if not isinstance(source, dict) or not source.get('id'):
                continue
            source_id = str(source['id'])
            aliases = {str(a).lower() for a in source.get('aliases', [])}
            if source_id.lower() in ('xiaohongshu', 'xhs') or 'xhs' in aliases:
                continue
            tag = 'Site:' + source_id
            source_name = str(source.get('name') or source_id)

            def _site_search(q, n=10, fresh='', *, _sid=source_id,
                             _name=source_name):
                raw = site_provider.search(_sid, q, max_results=n,
                                           freshness=fresh)
                if raw is None:
                    raise RuntimeError('Native site source unavailable: ' + _sid)
                return normalize_site_search_results(
                    raw, source_id=_sid, source_name=_name, max_results=n)

            site_engine_specs.append((tag, _site_search, 10))
            site_tags.append(tag)

    xhs_on = bool(requested and 'Xiaohongshu' in requested and native_search_available())
    plan = _rb.call('engine_ops', {
        'action': 'plan_engine_selection',
        'query': str(query or ''),
        'requested': requested,
        'freshness': str(freshness or ''),
        'free_engine_names': free_engine_names,
        'gateway_tags': gateway_tags,
        'site_tags': site_tags,
        'xhs_available': xhs_on,
        'free_policy': free_policy,
    })
    if not plan.get('ok'):
        raise EngineSelectionError(plan['reason'], plan['detail'])
    if plan.get('unknown_policy_warn'):
        logger.warning('[Search] Unknown free_engines=%r; using fallback', free_policy)

    engine_allow = set(plan['allow'])
    deferred_engines = set(plan['deferred'])
    allow_free_recovery = bool(plan['allow_free_recovery'])

    specs = list(web_engines) + gateway_engine_specs + site_engine_specs
    if xhs_on and 'Xiaohongshu' in engine_allow:
        specs.append(('Xiaohongshu', native_search, 10))
    return EngineSelection(
        tuple(spec for spec in specs if spec[0] in engine_allow | deferred_engines),
        frozenset(engine_allow), frozenset(deferred_engines), allow_free_recovery)
