"""Plan-key subscription accounts over the existing model-routing aggregate.

Pure account-id/fingerprint derivation, credential projection, supply
reconciliation, and bundle identity rekeying execute in pure Rust via
``packages/tofu-oauth``. This module owns discovery probing & repository I/O.
"""
from __future__ import annotations

import copy

from lib.log import get_logger
from lib.model_routing.domain import ModelRoutingError
from lib.oauth._rust_bridge import call as call_rust

logger = get_logger(__name__)

ACCOUNT_METHOD = 'api_key'
CREDIT_ACCOUNT_METHOD = 'api_credit'


def account_id_for_credential(provider: str, credential_id: str) -> str:
    """Stable opaque account id for one credential, without another registry."""
    return call_rust('account_id_for_credential', {
        'provider': provider,
        'credential_id': credential_id,
    })


def subject_fingerprint(provider: str, api_key: str) -> str:
    return call_rust('subject_fingerprint', {
        'provider': provider,
        'api_key': api_key,
    })


def secret_payload(api_key: str) -> str:
    return call_rust('secret_payload', {'api_key': api_key})


def plan_access(document, provider: str):
    return call_rust('plan_access', {'document': document, 'provider': provider})


def plan_credentials(document, provider: str) -> list[dict]:
    return call_rust('plan_credentials', {'document': document, 'provider': provider})


def build_credential(document, provider: str, credential_id: str, *,
                     secret_reference: str) -> dict:
    return call_rust('build_credential', {
        'document': document,
        'provider': provider,
        'credential_id': credential_id,
        'secret_reference': secret_reference,
    })


def merge_plan_provider(document: dict, provider: str, *, probed_models=None) -> str:
    """Add one plan subscription to a caller-owned aggregate candidate."""
    from lib.model_routing.catalog_merge import merge_missing_catalog_entities
    from lib.provider.provider_template_recipes import (
        ProviderTemplateRecipeError, compile_provider_template_bundle)

    if plan_access(document, provider) is not None:
        raise ModelRoutingError('Subscription is already connected',
                                kind='subscription_account_exists')
    try:
        bundle = compile_provider_template_bundle(
            provider, official_directory=document.get('models') or [],
            probed_models=probed_models)
    except ProviderTemplateRecipeError as error:
        raise ModelRoutingError(str(error), kind='subscription_account_unavailable') from error
    provider_row = dict(bundle['provider'])
    access_row = dict(bundle['provider_access'])
    document['providers'].append(provider_row)
    document['provider_accesses'].append(access_row)
    document['connections'].extend(copy.deepcopy(bundle.get('connections') or []))
    document['offerings'].extend(copy.deepcopy(bundle.get('offerings') or []))
    document['deployments'].extend(copy.deepcopy(bundle.get('deployments') or []))
    merge_missing_catalog_entities(document, bundle)
    return access_row['provider_access_id']


def probe_plan_catalog(provider: str, api_key: str) -> dict:
    """One authenticated plan listing, reduced to chat supply."""
    from lib.llm_dispatch.discovery import discover_models
    from lib.model_info.catalog_supply import eligible_catalog_rows
    from lib.oauth.subscriptions import plan_subscription

    spec = plan_subscription(provider)
    if spec is None:
        raise ModelRoutingError('Unknown subscription', kind='subscription_account_unavailable')
    from lib.provider.plan_key_verification import verify_plan_key_possession

    verify_plan_key_possession(provider, api_key)
    models, effective = discover_models(
        _base_url(provider), api_key, quiet_not_found=True, return_effective=True)
    rows = eligible_catalog_rows(
        [row for row in models or [] if isinstance(row, dict)])
    if not rows:
        raise ModelRoutingError('The plan key did not expose a model listing',
                                kind='subscription_account_key_rejected')
    return {'ok': True, 'models': rows, 'source': 'probe',
            'url': effective.rstrip('/') + '/models'}


def verify_plan_key(provider: str, api_key: str) -> dict:
    """Prove the plan key reaches the endpoint's listing and return that listing."""
    listing = probe_plan_catalog(provider, api_key)
    return {'ok': True, 'model_count': len(listing['models']),
            'models': listing['models'], 'source': 'probe', 'url': listing['url']}


def record_plan_catalog(boundary, provider: str, rows, source: str) -> bool:
    """Persist one successful plan listing as this subscription's baseline."""
    from lib.provider.subscription_catalog import save_last_good

    return save_last_good(boundary, provider, rows, source=source)


def authored_plan_wires(provider: str) -> set[str]:
    """Every identity one plan template authors (logical ids and wire ids)."""
    from lib.provider.provider_template_recipes import load_provider_templates

    template = next((row for row in load_provider_templates()
                     if row.get('key') == provider), None)
    return set(call_rust('authored_plan_wires', {'template': template}))


def reconcile_plan_supply(document: dict, provider: str, probed_models) -> list[str]:
    """Withdraw plan supply the plan's own listing no longer serves."""
    res = call_rust('reconcile_plan_supply', {
        'document': document,
        'provider': provider,
        'authored_wires': sorted(authored_plan_wires(provider)),
        'probed_models': list(probed_models or ()),
    })
    document.clear()
    document.update(res['document'])
    return res['withdrawn']


def _plan_api_key(document: dict, provider: str, repository, boundary) -> str:
    """First enabled plan credential's plaintext, or '' when unresolvable."""
    from lib.model_routing.dispatch_adapter import decode_credential_secret

    for credential in plan_credentials(document, provider):
        if not credential.get('enabled', True):
            continue
        reference = str(credential.get('secret_reference') or '').strip()
        if not reference:
            continue
        try:
            plaintext = repository.resolve_secret(boundary, reference)
            api_key, _oauth, _headers = decode_credential_secret(
                plaintext, kind=str(credential.get('kind') or 'api_key'))
        except Exception as exc:
            logger.debug('[PlanSupply] secret resolve failed for %s: %s',
                         provider, type(exc).__name__)
            continue
        if api_key:
            return api_key
    return ''


def refresh_plan_supply(boundary, provider: str, *, repository=None,
                        probe=None, _authority=None) -> dict:
    """Re-settle one connected plan's members from its own listing."""
    from lib.log import audit_log
    from lib.model_routing import ModelRoutingRepository
    from lib.model_routing.registration import prepare_registration_document

    repo = repository or ModelRoutingRepository()
    current = _authority if _authority is not None else repo.get(boundary)
    if plan_access(current.document, provider) is None:
        return {'ok': False, 'skipped': 'not_connected', 'catalog_source': 'template'}
    source = 'template'
    rows: list = []
    api_key = _plan_api_key(current.document, provider, repo, boundary)
    if api_key:
        try:
            listing = (probe(provider, api_key) if probe
                       else probe_plan_catalog(provider, api_key))
            rows = list(listing.get('models') or ())
            if rows:
                source = 'probe'
                record_plan_catalog(boundary, provider, rows,
                                    str(listing.get('url') or ''))
        except ModelRoutingError as exc:
            logger.warning('[PlanSupply] %s listing unavailable (%s); '
                           'keeping last good supply', provider, exc.kind)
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
        candidate = prepare_registration_document(
            document, previous=current.document)
        committed = repo.compare_and_swap(
            boundary, candidate, expected_revision=current.revision)
    except ModelRoutingError as exc:
        logger.info('[PlanSupply] %s reconcile skipped (%s)', provider, exc.kind)
        return {'ok': False, 'catalog_source': source,
                'withdrawn': withdrawn, 'error': exc.kind}
    audit_log('subscription_plan_supply_synced', provider=provider,
              catalog_source=source, withdrawn=withdrawn,
              model_routing_revision=committed.revision)
    logger.info('[PlanSupply] %s withdrew %d unlisted model(s) from a %s '
                'listing: %s', provider, len(withdrawn), source, withdrawn)
    return {'ok': True, 'catalog_source': source, 'withdrawn': withdrawn,
            'revision': committed.revision}


def refresh_plan_supplies(boundary, *, repository=None, probe=None) -> dict:
    """Re-settle every connected plan-key subscription from its own listing."""
    from concurrent.futures import ThreadPoolExecutor
    from lib.model_routing import ModelRoutingRepository
    from lib.oauth.subscriptions import subscription_specs

    repo = repository or ModelRoutingRepository()
    try:
        current = repo.get(boundary)
        document = current.document
    except Exception as exc:
        logger.warning('[PlanSupply] authority unavailable (%s); supply left '
                       'as installed', type(exc).__name__)
        return {}
    connected = {row.get('provider_id')
                 for row in document.get('provider_accesses') or ()
                 if isinstance(row, dict)}
    targets = [spec.provider_id for spec in subscription_specs()
               if spec.is_plan_key and spec.provider_id in connected]
    if not targets:
        return {}

    prefetched: dict[str, tuple[dict | None, Exception | None]] = {}
    if len(targets) > 1:
        probe_fn = probe or probe_plan_catalog
        probe_inputs = []
        for provider_id in targets:
            api_key = _plan_api_key(document, provider_id, repo, boundary)
            if api_key:
                probe_inputs.append((provider_id, api_key))
        if len(probe_inputs) > 1:
            def _run_probe(pid: str, key: str):
                try:
                    return probe_fn(pid, key), None
                except Exception as exc:
                    return None, exc

            with ThreadPoolExecutor(max_workers=len(probe_inputs)) as pool:
                futures = {
                    pid: pool.submit(_run_probe, pid, key)
                    for pid, key in probe_inputs
                }
                for pid, future in futures.items():
                    prefetched[pid] = future.result()

    results = {}
    cached_authority = current
    for provider_id in targets:
        provider_probe = probe
        if provider_id in prefetched:
            listing, error = prefetched[provider_id]

            def _prefetched_probe(_pid, _key, _listing=listing, _error=error):
                if _error is not None:
                    raise _error
                return _listing

            provider_probe = _prefetched_probe
        try:
            outcome = refresh_plan_supply(
                boundary, provider_id, repository=repo, probe=provider_probe,
                _authority=cached_authority)
            results[provider_id] = outcome
            if outcome.get('withdrawn'):
                cached_authority = None
        except Exception as exc:
            logger.warning('[PlanSupply] %s settle failed (%s); keeping '
                           'installed supply', provider_id,
                           type(exc).__name__)
            results[provider_id] = {'ok': False,
                                         'error': type(exc).__name__}
    return results


def _base_url(provider: str) -> str:
    from lib.provider.provider_template_recipes import load_provider_templates

    template = next((row for row in load_provider_templates()
                     if row.get('key') == provider), None)
    if template is None or not template.get('base_url'):
        raise ModelRoutingError('Unknown subscription', kind='subscription_account_unavailable')
    return str(template['base_url'])


def new_credential_id() -> str:
    return call_rust('generate_prefixed_id', {'prefix': 'cred_', 'num_bytes': 16})


def plan_account_rows(document, provider: str, account_rows) -> list[dict]:
    """Project every plan credential as an account, row metadata when present."""
    return call_rust('plan_account_rows', {
        'document': document,
        'provider': provider,
        'account_rows': list(account_rows or ()),
    })


def credential_for_account(document, provider: str, account_id: str):
    return call_rust('credential_for_account', {
        'document': document,
        'provider': provider,
        'account_id': account_id,
    })


# ── Companion API credit (API 增金) over the same routing aggregate ─────

def credit_provider_id(provider: str) -> str:
    from lib.oauth.subscriptions import companion_credit_provider_id

    return companion_credit_provider_id(provider)


def credit_account_id_for_credential(provider: str, credential_id: str) -> str:
    return account_id_for_credential(credit_provider_id(provider), credential_id)


def credit_subject_fingerprint(provider: str, api_key: str, base_url: str = '') -> str:
    return call_rust('credit_subject_fingerprint', {
        'provider': provider,
        'api_key': api_key,
        'base_url': str(base_url or ''),
    })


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
    if not pid:
        return None
    return credential_for_account(document, pid, account_id)


def verify_api_credit_key(provider: str, api_key: str, *, base_url: str | None = None) -> dict:
    """Verify a companion API credit key against the preset or override endpoint."""
    from lib.byo.byo_egress import EgressDenied, validate_egress_url
    from lib.llm_dispatch.discovery import discover_models
    from lib.model_info.catalog_supply import eligible_catalog_rows
    from lib.oauth.subscriptions import (
        companion_api_preset, resolve_companion_base_url, subscription_spec)

    spec = subscription_spec(provider)
    if spec is None:
        raise ModelRoutingError('Unknown subscription',
                                kind='subscription_account_unavailable')
    preset = companion_api_preset(provider)
    try:
        resolved_url = resolve_companion_base_url(provider, base_url)
    except ValueError as exc:
        code = str(exc)
        if code == 'base_url_required':
            raise ModelRoutingError(
                'A companion API base URL is required for this subscription',
                kind='subscription_account_base_url_required', field='base_url') from exc
        raise ModelRoutingError(
            'Invalid companion API base URL',
            kind='subscription_account_base_url_invalid', field='base_url') from exc
    try:
        validate_egress_url(resolved_url)
    except EgressDenied as exc:
        raise ModelRoutingError(
            str(exc), kind='subscription_account_base_url_invalid',
            field='base_url') from exc
    models, effective = discover_models(
        resolved_url, api_key, protocol=preset['discovery_protocol'],
        quiet_not_found=True, return_effective=True)
    rows = eligible_catalog_rows(
        [row for row in models or [] if isinstance(row, dict)])
    if not rows:
        raise ModelRoutingError(
            'The companion API key was rejected or did not expose any models',
            kind='subscription_account_key_rejected')
    return {
        'ok': True,
        'model_count': len(rows),
        'models': rows,
        'source': 'probe',
        'base_url': effective.rstrip('/'),
        'url': effective.rstrip('/') + '/models',
        'preset': preset,
    }


def _rekey_bundle_identity(bundle: dict, *, provider_id: str, display_name: str,
                           brand: str, base_url: str) -> dict:
    """Retarget a compiled template bundle onto a linked ``sub_credit_*`` provider."""
    return call_rust('rekey_bundle_identity', {
        'bundle': bundle,
        'provider_id': provider_id,
        'display_name': display_name,
        'brand': brand,
        'base_url': base_url,
    })


def merge_api_credit_provider(document: dict, provider: str, *, base_url: str,
                              probed_models) -> str:
    """Create the linked companion API credit provider on a caller-owned candidate."""
    from lib.model_routing.catalog_merge import merge_missing_catalog_entities
    from lib.model_routing.discovered_provider import build_discovered_provider_bundle
    from lib.oauth.subscriptions import companion_api_preset, subscription_spec
    from lib.provider.provider_template_recipes import (
        ProviderTemplateRecipeError, compile_provider_template_bundle)

    spec = subscription_spec(provider)
    if spec is None:
        raise ModelRoutingError('Unknown subscription',
                                kind='subscription_account_unavailable')
    credit_pid = credit_provider_id(provider)
    if plan_access(document, credit_pid) is not None:
        raise ModelRoutingError('Companion API credit provider already exists',
                                kind='subscription_account_exists')
    preset = companion_api_preset(provider)
    display_name = f'{spec.name} · API'
    bundle = None
    template_key = preset.get('template_key') or ''
    if template_key:
        try:
            compiled = compile_provider_template_bundle(
                template_key, official_directory=document.get('models') or [],
                probed_models=probed_models)
            if compiled.get('offerings'):
                bundle = _rekey_bundle_identity(
                    compiled, provider_id=credit_pid, display_name=display_name,
                    brand=spec.brand or 'generic', base_url=base_url)
        except ProviderTemplateRecipeError:
            bundle = None
    if bundle is None:
        bundle = build_discovered_provider_bundle(
            provider_id=credit_pid,
            display_name=display_name,
            brand=spec.brand or 'generic',
            base_url=base_url,
            models=probed_models,
            protocol=preset.get('protocol') or 'openai_chat',
            official_directory=document.get('models') or [],
        )
        for conn in bundle.get('connections') or ():
            conn['priority'] = 100
        for off in bundle.get('offerings') or ():
            off['priority'] = 100
        for dep in bundle.get('deployments') or ():
            dep['priority'] = 100
    document['providers'].append(dict(bundle['provider']))
    document['provider_accesses'].append(dict(bundle['provider_access']))
    document['connections'].extend(copy.deepcopy(bundle.get('connections') or []))
    document['offerings'].extend(copy.deepcopy(bundle.get('offerings') or []))
    document['deployments'].extend(copy.deepcopy(bundle.get('deployments') or []))
    merge_missing_catalog_entities(document, bundle)
    return str(bundle['provider_access']['provider_access_id'])


def update_credit_base_url(document: dict, provider: str, base_url: str) -> None:
    access = credit_access(document, provider)
    if access is None or not base_url:
        return
    access_id = access['provider_access_id']
    for connection in document.get('connections') or ():
        if connection.get('provider_access_id') == access_id:
            connection['base_url'] = base_url.rstrip('/')
            return


def build_credit_credential(document, provider: str, credential_id: str, *,
                            secret_reference: str) -> dict:
    return build_credential(
        document, credit_provider_id(provider), credential_id,
        secret_reference=secret_reference)


def credit_account_rows(document, provider: str, account_rows) -> list[dict]:
    """Project companion API credit credentials for one subscription."""
    return call_rust('credit_account_rows', {
        'document': document,
        'provider': provider,
        'account_rows': list(account_rows or ()),
    })


__all__ = [
    'ACCOUNT_METHOD',
    'CREDIT_ACCOUNT_METHOD',
    'account_id_for_credential',
    'authored_plan_wires',
    'build_credential',
    'build_credit_credential',
    'credit_access',
    'credit_account_id_for_credential',
    'credit_account_rows',
    'credit_base_url',
    'credit_credential_for_account',
    'credit_credentials',
    'credit_provider_id',
    'credit_subject_fingerprint',
    'credential_for_account',
    'merge_api_credit_provider',
    'merge_plan_provider',
    'new_credential_id',
    'plan_access',
    'plan_account_rows',
    'plan_credentials',
    'probe_plan_catalog',
    'reconcile_plan_supply',
    'record_plan_catalog',
    'refresh_plan_supplies',
    'refresh_plan_supply',
    'secret_payload',
    'subject_fingerprint',
    'update_credit_base_url',
    'verify_api_credit_key',
    'verify_plan_key',
]
