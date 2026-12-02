"""Plan-key subscription accounts over the model-routing aggregate; pure logic in Rust."""
from __future__ import annotations

import copy

from lib.log import get_logger
from lib.model_routing.domain import ModelRoutingError
from lib.oauth._rust_bridge import call as call_rust

logger = get_logger(__name__)
ACCOUNT_METHOD = 'api_key'
CREDIT_ACCOUNT_METHOD = 'api_credit'


def account_id_for_credential(provider: str, credential_id: str) -> str:
    return call_rust('account_id_for_credential', {'provider': provider, 'credential_id': credential_id})


def subject_fingerprint(provider: str, api_key: str) -> str:
    return call_rust('subject_fingerprint', {'provider': provider, 'api_key': api_key})


def secret_payload(api_key: str) -> str:
    return call_rust('secret_payload', {'api_key': api_key})


def plan_access(document, provider: str):
    return call_rust('plan_access', {'document': document, 'provider': provider})


def plan_credentials(document, provider: str) -> list[dict]:
    return call_rust('plan_credentials', {'document': document, 'provider': provider})


def build_credential(document, provider: str, credential_id: str, *, secret_reference: str) -> dict:
    return call_rust('build_credential', {
        'document': document, 'provider': provider, 'credential_id': credential_id, 'secret_reference': secret_reference,
    })


def merge_plan_provider(document: dict, provider: str, *, probed_models=None) -> str:
    from lib.model_routing.catalog_merge import merge_missing_catalog_entities
    from lib.provider.provider_template_recipes import ProviderTemplateRecipeError, compile_provider_template_bundle
    if plan_access(document, provider) is not None:
        raise ModelRoutingError('Subscription is already connected', kind='subscription_account_exists')
    try:
        bundle = compile_provider_template_bundle(provider, official_directory=document.get('models') or [], probed_models=probed_models)
    except ProviderTemplateRecipeError as error:
        raise ModelRoutingError(str(error), kind='subscription_account_unavailable') from error
    res = call_rust('apply_bundle_to_document', {'document': document, 'bundle': bundle, 'set_credit_priority': False})
    document.clear()
    document.update(res['document'])
    merge_missing_catalog_entities(document, bundle)
    return res['provider_access_id']


def probe_plan_catalog(provider: str, api_key: str) -> dict:
    from lib.llm_dispatch.discovery import discover_models
    from lib.model_info.catalog_supply import eligible_catalog_rows
    from lib.oauth.subscriptions import plan_subscription
    from lib.provider.plan_key_verification import verify_plan_key_possession
    if plan_subscription(provider) is None:
        raise ModelRoutingError('Unknown subscription', kind='subscription_account_unavailable')
    verify_plan_key_possession(provider, api_key)
    models, effective = discover_models(_base_url(provider), api_key, quiet_not_found=True, return_effective=True)
    rows = eligible_catalog_rows([r for r in models or [] if isinstance(r, dict)])
    if not rows:
        raise ModelRoutingError('The plan key did not expose a model listing', kind='subscription_account_key_rejected')
    return {'ok': True, 'models': rows, 'source': 'probe', 'url': effective.rstrip('/') + '/models'}


def verify_plan_key(provider: str, api_key: str) -> dict:
    listing = probe_plan_catalog(provider, api_key)
    return {'ok': True, 'model_count': len(listing['models']), 'models': listing['models'], 'source': 'probe', 'url': listing['url']}


def record_plan_catalog(boundary, provider: str, rows, source: str) -> bool:
    from lib.provider.subscription_catalog import save_last_good
    return save_last_good(boundary, provider, rows, source=source)


def authored_plan_wires(provider: str) -> set[str]:
    from lib.provider.provider_template_recipes import load_provider_templates
    template = next((r for r in load_provider_templates() if r.get('key') == provider), None)
    return set(call_rust('authored_plan_wires', {'template': template}))


def reconcile_plan_supply(document: dict, provider: str, probed_models) -> list[str]:
    res = call_rust('reconcile_plan_supply', {
        'document': document, 'provider': provider,
        'authored_wires': sorted(authored_plan_wires(provider)), 'probed_models': list(probed_models or ()),
    })
    document.clear()
    document.update(res['document'])
    return res['withdrawn']


def _plan_api_key(document: dict, provider: str, repository, boundary) -> str:
    from lib.model_routing.dispatch_adapter import decode_credential_secret
    for cred in plan_credentials(document, provider):
        ref = str(cred.get('secret_reference') or '').strip()
        if not cred.get('enabled', True) or not ref:
            continue
        try:
            api_key, _, _ = decode_credential_secret(repository.resolve_secret(boundary, ref), kind=str(cred.get('kind') or 'api_key'))
        except Exception as exc:
            logger.debug('[PlanSupply] secret resolve failed for %s: %s', provider, type(exc).__name__)
            continue
        if api_key:
            return api_key
    return ''


def refresh_plan_supply(boundary, provider: str, *, repository=None, probe=None, _authority=None) -> dict:
    from lib.log import audit_log
    from lib.model_routing import ModelRoutingRepository
    from lib.model_routing.registration import prepare_registration_document
    repo = repository or ModelRoutingRepository()
    current = _authority if _authority is not None else repo.get(boundary)
    if plan_access(current.document, provider) is None:
        return {'ok': False, 'skipped': 'not_connected', 'catalog_source': 'template'}
    source, rows = 'template', []
    if (api_key := _plan_api_key(current.document, provider, repo, boundary)):
        try:
            listing = (probe or probe_plan_catalog)(provider, api_key)
            rows = list(listing.get('models') or ())
            if rows:
                source = 'probe'
                record_plan_catalog(boundary, provider, rows, str(listing.get('url') or ''))
        except ModelRoutingError as exc:
            logger.warning('[PlanSupply] %s listing unavailable (%s); keeping last good supply', provider, exc.kind)
    if not rows:
        from lib.provider.subscription_catalog import load_last_good
        rows = load_last_good(boundary, provider)
        if rows:
            source = 'last_good'
    if not rows:
        return {'ok': True, 'catalog_source': 'template', 'withdrawn': []}
    document = copy.deepcopy(current.document)
    withdrawn = reconcile_plan_supply(document, provider, rows)
    if not withdrawn:
        return {'ok': True, 'catalog_source': source, 'withdrawn': []}
    try:
        candidate = prepare_registration_document(document, previous=current.document)
        committed = repo.compare_and_swap(boundary, candidate, expected_revision=current.revision)
    except ModelRoutingError as exc:
        logger.info('[PlanSupply] %s reconcile skipped (%s)', provider, exc.kind)
        return {'ok': False, 'catalog_source': source, 'withdrawn': withdrawn, 'error': exc.kind}
    audit_log('subscription_plan_supply_synced', provider=provider, catalog_source=source,
              withdrawn=withdrawn, model_routing_revision=committed.revision)
    logger.info('[PlanSupply] %s withdrew %d unlisted model(s) from a %s listing: %s',
                provider, len(withdrawn), source, withdrawn)
    return {'ok': True, 'catalog_source': source, 'withdrawn': withdrawn, 'revision': committed.revision}


def refresh_plan_supplies(boundary, *, repository=None, probe=None) -> dict:
    from concurrent.futures import ThreadPoolExecutor
    from lib.model_routing import ModelRoutingRepository
    from lib.oauth.subscriptions import subscription_specs
    repo = repository or ModelRoutingRepository()
    try:
        current = repo.get(boundary)
    except Exception as exc:
        logger.warning('[PlanSupply] authority unavailable (%s); supply left as installed', type(exc).__name__)
        return {}
    targets = call_rust('connected_plan_targets', {
        'document': current.document, 'plan_provider_ids': [s.provider_id for s in subscription_specs() if s.is_plan_key],
    })
    if not targets:
        return {}
    prefetched: dict[str, tuple[dict | None, Exception | None]] = {}
    if len(targets) > 1:
        probe_fn = probe or probe_plan_catalog
        inputs = [(pid, k) for pid in targets if (k := _plan_api_key(current.document, pid, repo, boundary))]
        if len(inputs) > 1:
            def _run(pid: str, key: str):
                try:
                    return probe_fn(pid, key), None
                except Exception as exc:
                    return None, exc
            with ThreadPoolExecutor(max_workers=len(inputs)) as pool:
                futs = {pid: pool.submit(_run, pid, key) for pid, key in inputs}
                prefetched = {pid: f.result() for pid, f in futs.items()}
    results, cached_auth = {}, current
    for pid in targets:
        p_probe = probe
        if pid in prefetched:
            listing, err = prefetched[pid]
            p_probe = lambda _p, _k, _l=listing, _e=err: (_ for _ in ()).throw(_e) if _e is not None else _l  # noqa: E731
        try:
            outcome = refresh_plan_supply(boundary, pid, repository=repo, probe=p_probe, _authority=cached_auth)
            results[pid] = outcome
            if outcome.get('withdrawn'):
                cached_auth = None
        except Exception as exc:
            logger.warning('[PlanSupply] %s settle failed (%s); keeping installed supply', pid, type(exc).__name__)
            results[pid] = {'ok': False, 'error': type(exc).__name__}
    return results


def _base_url(provider: str) -> str:
    from lib.provider.provider_template_recipes import load_provider_templates
    template = next((r for r in load_provider_templates() if r.get('key') == provider), None)
    if template is None or not template.get('base_url'):
        raise ModelRoutingError('Unknown subscription', kind='subscription_account_unavailable')
    return str(template['base_url'])


def new_credential_id() -> str:
    return call_rust('generate_prefixed_id', {'prefix': 'cred_', 'num_bytes': 16})


def plan_account_rows(document, provider: str, account_rows) -> list[dict]:
    return call_rust('plan_account_rows', {'document': document, 'provider': provider, 'account_rows': list(account_rows or ())})


def credential_for_account(document, provider: str, account_id: str):
    return call_rust('credential_for_account', {'document': document, 'provider': provider, 'account_id': account_id})


def credit_provider_id(provider: str) -> str:
    from lib.oauth.subscriptions import companion_credit_provider_id
    return companion_credit_provider_id(provider)


def credit_account_id_for_credential(provider: str, credential_id: str) -> str:
    return account_id_for_credential(credit_provider_id(provider), credential_id)


def credit_subject_fingerprint(provider: str, api_key: str, base_url: str = '') -> str:
    return call_rust('credit_subject_fingerprint', {'provider': provider, 'api_key': api_key, 'base_url': str(base_url or '')})


def credit_access(document, provider: str):
    pid = credit_provider_id(provider)
    return plan_access(document, pid) if pid else None


def credit_credentials(document, provider: str) -> list[dict]:
    pid = credit_provider_id(provider)
    return plan_credentials(document, pid) if pid else []


def credit_base_url(document, provider: str) -> str:
    return call_rust('credit_base_url', {'document': document, 'provider': provider})


def credit_credential_for_account(document, provider: str, account_id: str):
    pid = credit_provider_id(provider)
    return credential_for_account(document, pid, account_id) if pid else None


def verify_api_credit_key(provider: str, api_key: str, *, base_url: str | None = None) -> dict:
    from lib.byo.byo_egress import EgressDenied, validate_egress_url
    from lib.llm_dispatch.discovery import discover_models
    from lib.model_info.catalog_supply import eligible_catalog_rows
    from lib.oauth.subscriptions import companion_api_preset, subscription_spec
    if subscription_spec(provider) is None:
        raise ModelRoutingError('Unknown subscription', kind='subscription_account_unavailable')
    preset = companion_api_preset(provider)
    resolved_url = call_rust('resolve_credit_base_url_checked', {
        'provider': str(provider or ''), 'base_url': None if base_url is None else str(base_url), 'with_field': True,
    })
    try:
        validate_egress_url(resolved_url)
    except EgressDenied as exc:
        raise ModelRoutingError(str(exc), kind='subscription_account_base_url_invalid', field='base_url') from exc
    models, effective = discover_models(resolved_url, api_key, protocol=preset['discovery_protocol'],
                                        quiet_not_found=True, return_effective=True)
    rows = eligible_catalog_rows([r for r in models or [] if isinstance(r, dict)])
    if not rows:
        raise ModelRoutingError('The companion API key was rejected or did not expose any models',
                                kind='subscription_account_key_rejected')
    base = effective.rstrip('/')
    return {'ok': True, 'model_count': len(rows), 'models': rows, 'source': 'probe',
            'base_url': base, 'url': base + '/models', 'preset': preset}


def _rekey_bundle_identity(bundle: dict, *, provider_id: str, display_name: str, brand: str, base_url: str) -> dict:
    return call_rust('rekey_bundle_identity', {
        'bundle': bundle, 'provider_id': provider_id, 'display_name': display_name, 'brand': brand, 'base_url': base_url,
    })


def merge_api_credit_provider(document: dict, provider: str, *, base_url: str, probed_models) -> str:
    from lib.model_routing.catalog_merge import merge_missing_catalog_entities
    from lib.model_routing.discovered_provider import build_discovered_provider_bundle
    from lib.oauth.subscriptions import companion_api_preset, subscription_spec
    from lib.provider.provider_template_recipes import ProviderTemplateRecipeError, compile_provider_template_bundle
    spec = subscription_spec(provider)
    if spec is None:
        raise ModelRoutingError('Unknown subscription', kind='subscription_account_unavailable')
    credit_pid = credit_provider_id(provider)
    if plan_access(document, credit_pid) is not None:
        raise ModelRoutingError('Companion API credit provider already exists', kind='subscription_account_exists')
    preset = companion_api_preset(provider)
    display_name, brand = f'{spec.name} · API', spec.brand or 'generic'
    bundle, is_discovered = None, False
    if (template_key := preset.get('template_key') or ''):
        try:
            compiled = compile_provider_template_bundle(template_key, official_directory=document.get('models') or [],
                                                        probed_models=probed_models)
            if compiled.get('offerings'):
                bundle = _rekey_bundle_identity(compiled, provider_id=credit_pid, display_name=display_name,
                                                brand=brand, base_url=base_url)
        except ProviderTemplateRecipeError:
            bundle = None
    if bundle is None:
        is_discovered = True
        bundle = build_discovered_provider_bundle(
            provider_id=credit_pid, display_name=display_name, brand=brand, base_url=base_url,
            models=probed_models, protocol=preset.get('protocol') or 'openai_chat',
            official_directory=document.get('models') or [])
    res = call_rust('apply_bundle_to_document', {'document': document, 'bundle': bundle, 'set_credit_priority': is_discovered})
    document.clear()
    document.update(res['document'])
    merge_missing_catalog_entities(document, bundle)
    return str(res['provider_access_id'])


def update_credit_base_url(document: dict, provider: str, base_url: str) -> None:
    updated = call_rust('update_credit_base_url_in_document', {'document': document, 'provider': provider, 'base_url': base_url or ''})
    document.clear()
    document.update(updated)


def build_credit_credential(document, provider: str, credential_id: str, *, secret_reference: str) -> dict:
    return build_credential(document, credit_provider_id(provider), credential_id, secret_reference=secret_reference)


def credit_account_rows(document, provider: str, account_rows) -> list[dict]:
    return call_rust('credit_account_rows', {'document': document, 'provider': provider, 'account_rows': list(account_rows or ())})


__all__ = [
    'ACCOUNT_METHOD', 'CREDIT_ACCOUNT_METHOD', 'account_id_for_credential', 'authored_plan_wires',
    'build_credential', 'build_credit_credential', 'credit_access', 'credit_account_id_for_credential',
    'credit_account_rows', 'credit_base_url', 'credit_credential_for_account', 'credit_credentials',
    'credit_provider_id', 'credit_subject_fingerprint', 'credential_for_account', 'merge_api_credit_provider',
    'merge_plan_provider', 'new_credential_id', 'plan_access', 'plan_account_rows', 'plan_credentials',
    'probe_plan_catalog', 'reconcile_plan_supply', 'record_plan_catalog', 'refresh_plan_supplies',
    'refresh_plan_supply', 'secret_payload', 'subject_fingerprint', 'update_credit_base_url',
    'verify_api_credit_key', 'verify_plan_key',
]
