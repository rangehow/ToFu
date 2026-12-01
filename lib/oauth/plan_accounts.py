"""Plan-key subscription accounts over the existing model-routing aggregate.

A plan-key account is one routing credential of one subscription provider. The
credential owns the encrypted plan key and its model grants; the private
subscription-account row only adds alias, default selection and the keyed
subject fingerprint used to reject a duplicate key. Legacy providers connected
before this model existed project their credentials as accounts without a row,
so no migration pass is needed.
"""
from __future__ import annotations

import copy
import hashlib
import json
import secrets

from lib.log import get_logger
from lib.model_routing.domain import ModelRoutingError

logger = get_logger(__name__)

ACCOUNT_METHOD = 'api_key'
CREDIT_ACCOUNT_METHOD = 'api_credit'


def account_id_for_credential(provider: str, credential_id: str) -> str:
    """Stable opaque account id for one credential, without another registry."""
    digest = hashlib.sha256(
        f'subscription-account\0{provider}\0{credential_id}'.encode()).hexdigest()
    return 'oa_' + digest[:32]


def subject_fingerprint(provider: str, api_key: str) -> str:
    return hashlib.sha256(f'{provider}\0{api_key}'.encode()).hexdigest()


def secret_payload(api_key: str) -> str:
    return json.dumps({
        'format': 'tofu.credential-secret/v1',
        'api_key': api_key,
        'oauth': '',
        'extra_headers': {},
    }, allow_nan=False)


def plan_access(document, provider: str):
    for access in document.get('provider_accesses') or ():
        if access.get('provider_id') == provider:
            return access
    return None


def plan_credentials(document, provider: str) -> list[dict]:
    access = plan_access(document, provider)
    if access is None:
        return []
    access_id = access['provider_access_id']
    return [dict(row) for row in document.get('credentials') or ()
            if row.get('provider_access_id') == access_id]


def _credential_authorization(document, access_id: str) -> dict:
    connection_ids = [
        row['connection_id'] for row in document.get('connections') or ()
        if row.get('provider_access_id') == access_id and row.get('enabled', True)
    ]
    models = {}
    for offering in document.get('offerings') or ():
        if offering.get('provider_access_id') != access_id:
            continue
        if offering.get('identity_state') != 'confirmed' or not offering.get('enabled', True):
            continue
        ref = offering.get('model') or {}
        if ref.get('creator_id') and ref.get('model_id'):
            models[(ref['creator_id'], ref['model_id'])] = {
                'creator_id': ref['creator_id'], 'model_id': ref['model_id']}
    return {'connection_ids': connection_ids,
            'models': [models[key] for key in sorted(models)]}


def build_credential(document, provider: str, credential_id: str, *,
                     secret_reference: str) -> dict:
    access = plan_access(document, provider)
    if access is None:
        raise ModelRoutingError('Subscription account is unavailable',
                                kind='subscription_account_unavailable')
    return {
        'credential_id': credential_id,
        'provider_access_id': access['provider_access_id'],
        'kind': 'api_key',
        'secret_reference': secret_reference,
        'key_hint': '',
        'enabled': True,
        'authorization': _credential_authorization(
            document, access['provider_access_id']),
        'quota_policy': {},
    }


def merge_plan_provider(document: dict, provider: str, *, probed_models=None) -> str:
    """Add one plan subscription to a caller-owned aggregate candidate.

    Returns the created ProviderAccess id. ``probed_models`` is the plan's own
    authenticated listing: it decides membership, so the authored template
    contributes capability facts only for the wire ids that listing reported
    and never adds a model on its own. Omitting it (offline tooling) compiles
    the authored full roster, which is the cold-start fallback.
    """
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
    # The template's placeholder credential is replaced by one real account.
    merge_missing_catalog_entities(document, bundle)
    return access_row['provider_access_id']


def probe_plan_catalog(provider: str, api_key: str) -> dict:
    """One authenticated plan listing, reduced to chat supply.

    Uses the shared discovery tranche (which applies the use-time egress
    guard) and the common ``catalog_supply`` admission, so embedding, decision
    and out-of-plan rows never claim a chat member. An unusable listing raises
    the existing typed rejection.
    """
    from lib.llm_dispatch.discovery import discover_models
    from lib.model_info.catalog_supply import eligible_catalog_rows
    from lib.oauth.subscriptions import plan_subscription

    spec = plan_subscription(provider)
    if spec is None:
        raise ModelRoutingError('Unknown subscription', kind='subscription_account_unavailable')
    # A public /models listing proves reachability, not key possession. The
    # provider registry runs its own authenticated identity read first.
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
    """Prove the plan key reaches the endpoint's listing and return that listing.

    The listing is the membership evidence this connect carries; an empty one
    stays a rejection, because a plan key that cannot name its own supply must
    not acquire routing credentials.
    """
    listing = probe_plan_catalog(provider, api_key)
    return {'ok': True, 'model_count': len(listing['models']),
            'models': listing['models'], 'source': 'probe', 'url': listing['url']}


def record_plan_catalog(boundary, provider: str, rows, source: str) -> bool:
    """Persist one successful plan listing as this subscription's baseline.

    Reuses the subscription catalog's cold-start snapshot: its ``source`` and
    ``fetched_at`` are what make the probe (versus the authored template)
    observable later.
    """
    from lib.provider.subscription_catalog import save_last_good

    return save_last_good(boundary, provider, rows, source=source)


def _probed_wire_ids(probed_models) -> set[str]:
    return {str(row.get('model_id') or '').strip() for row in probed_models or ()
            if isinstance(row, dict)} - {''}


def authored_plan_wires(provider: str) -> set[str]:
    """Every identity one plan template authors (logical ids and wire ids)."""
    from lib.provider.provider_template_recipes import load_provider_templates

    template = next((row for row in load_provider_templates()
                     if row.get('key') == provider), None)
    if template is None:
        return set()
    authored: set[str] = set()
    for recipe in template.get('offering_recipes') or ():
        model_id = str(recipe.get('model_id') or '').strip()
        if model_id:
            authored.add(model_id)
        authored.update(str(wire).strip()
                        for wire in recipe.get('request_ids') or ()
                        if str(wire).strip())
    return authored


def reconcile_plan_supply(document: dict, provider: str, probed_models) -> list[str]:
    """Withdraw plan supply the plan's own listing no longer serves.

    A plan template is a cold-start baseline, so a listed roster is the only
    evidence that makes its offline rows unavailable. Withdrawal is the same
    structural rule the catalog sync applies to its own ``csync-offering-``
    rows: only rows this template authored are candidates (its logical ids,
    its wire ids, and their Deployments), a ``csync-`` row keeps its own
    withdrawal rule, and an Offering no recipe authors is owner supply and is
    never touched. Withdrawn identities keep their ``revocation_history``.
    """
    access = plan_access(document, provider)
    if access is None:
        return []
    authored = authored_plan_wires(provider)
    probed = _probed_wire_ids(probed_models)
    if not authored or not probed:
        return []
    access_id = access['provider_access_id']
    offerings = {row.get('offering_id'): row for row in document.get('offerings') or ()
                 if isinstance(row, dict) and row.get('provider_access_id') == access_id}
    deployments: dict[str, list[dict]] = {}
    for row in document.get('deployments') or ():
        if isinstance(row, dict):
            deployments.setdefault(row.get('offering_id'), []).append(row)

    withdrawn: list[str] = []
    doomed_offerings: set[str] = set()
    doomed_deployments: set[str] = set()
    withdrawn_models: set[tuple[str, str]] = set()
    for offering_id, offering in offerings.items():
        if str(offering_id).startswith('csync-offering-'):
            continue
        model = offering.get('model') or {}
        wires = [str(row.get('wire_model_id') or '').strip()
                 for row in deployments.get(offering_id) or ()]
        if not ((model.get('model_id') in authored)
                or (str(offering.get('pending_model_id') or '') in authored)
                or any(wire in authored for wire in wires)):
            continue
        if not any(wire in probed for wire in wires):
            doomed_offerings.add(offering_id)
            withdrawn.append(str(model.get('model_id')
                                  or offering.get('pending_model_id') or offering_id))
            if model.get('creator_id') and model.get('model_id'):
                withdrawn_models.add((model['creator_id'], model['model_id']))
            continue
        for row in deployments.get(offering_id) or ():
            wire = str(row.get('wire_model_id') or '').strip()
            if wire in authored and wire not in probed:
                doomed_deployments.add(str(row.get('deployment_id') or ''))
    if not doomed_offerings and not doomed_deployments:
        return []

    document['offerings'] = [
        row for row in document.get('offerings') or ()
        if str(row.get('offering_id') or '') not in doomed_offerings]
    document['deployments'] = [
        row for row in document.get('deployments') or ()
        if str(row.get('offering_id') or '') not in doomed_offerings
        and str(row.get('deployment_id') or '') not in doomed_deployments]
    if withdrawn_models:
        for credential in document.get('credentials') or ():
            if credential.get('provider_access_id') != access_id:
                continue
            authorization = credential.get('authorization') or {}
            authorization['models'] = [
                grant for grant in authorization.get('models') or ()
                if (grant.get('creator_id'), grant.get('model_id')) not in withdrawn_models]
    return sorted(withdrawn)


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
    """Re-settle one connected plan's members from its own listing.

    Probe first: a successful listing is the member set and the durable
    baseline. Only when the endpoint is unusable do the last successful
    listing and then the authored template describe supply, which
    ``catalog_source`` reports. A plan with neither keeps its installed
    roster untouched — the authored fallback — so an outage never withdraws
    supply.
    """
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
        # A concurrent writer owns this revision; the next pass re-reads.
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
    """Re-settle every connected plan-key subscription from its own listing.

    Best effort by contract: this rides a status read, so an unreadable
    authority or one unreachable endpoint never fails the caller. Each
    provider settles independently; a failure keeps its installed roster.
    """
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
    return 'cred_' + secrets.token_hex(16)


def plan_account_rows(document, provider: str, account_rows) -> list[dict]:
    """Project every plan credential as an account, row metadata when present.

    A connected plan created before subscription accounts existed still shows
    one account per credential; its deterministic id is the same id a later
    rename/default command persists.
    """
    rows_by_credential = {
        row.get('credential_id'): row for row in account_rows
        if row.get('provider') == provider and row.get('credential_id')
    }
    accounts = []
    for credential in plan_credentials(document, provider):
        credential_id = str(credential.get('credential_id') or '')
        if not credential_id:
            continue
        metadata = rows_by_credential.get(credential_id) or {}
        accounts.append({
            'account_id': metadata.get('account_id')
            or account_id_for_credential(provider, credential_id),
            'alias': str(metadata.get('alias') or ''),
            'status': 'authorized' if credential.get('enabled', True) else 'disabled',
            'method': ACCOUNT_METHOD,
            'credential_id': credential_id,
            'is_default': bool(metadata.get('is_default')),
            'key_hint': str(credential.get('key_hint') or ''),
            'expires_at': 0,
        })
    accounts.sort(key=lambda row: (not row['is_default'], row['account_id']))
    return accounts


def credential_for_account(document, provider: str, account_id: str):
    for credential in plan_credentials(document, provider):
        if account_id_for_credential(provider, str(credential['credential_id'])) == account_id:
            return credential
    return None


# ── Companion API credit (API 增金) over the same routing aggregate ─────

def credit_provider_id(provider: str) -> str:
    from lib.oauth.subscriptions import companion_credit_provider_id

    return companion_credit_provider_id(provider)


def credit_account_id_for_credential(provider: str, credential_id: str) -> str:
    return account_id_for_credential(credit_provider_id(provider), credential_id)


def credit_subject_fingerprint(provider: str, api_key: str, base_url: str = '') -> str:
    from lib.oauth.subscriptions import canonical_subscription_id

    canonical = canonical_subscription_id(provider)
    normalized_url = str(base_url or '').strip().rstrip('/')
    return hashlib.sha256(
        f'api_credit\0{canonical}\0{normalized_url}\0{api_key}'.encode()).hexdigest()


def credit_access(document, provider: str):
    pid = credit_provider_id(provider)
    return plan_access(document, pid) if pid else None


def credit_credentials(document, provider: str) -> list[dict]:
    pid = credit_provider_id(provider)
    return plan_credentials(document, pid) if pid else []


def credit_base_url(document, provider: str) -> str:
    access = credit_access(document, provider)
    if access is None:
        return ''
    access_id = access['provider_access_id']
    for connection in document.get('connections') or ():
        if connection.get('provider_access_id') == access_id and connection.get('base_url'):
            return str(connection['base_url'])
    return ''


def credit_credential_for_account(document, provider: str, account_id: str):
    pid = credit_provider_id(provider)
    if not pid:
        return None
    for credential in plan_credentials(document, pid):
        if account_id_for_credential(pid, str(credential['credential_id'])) == account_id:
            return credential
    return None


def verify_api_credit_key(provider: str, api_key: str, *, base_url: str | None = None) -> dict:
    """Verify a companion API credit key against the preset or override endpoint.

    Uses the shared discovery transport (which applies the use-time SSRF egress
    guard) and ``eligible_catalog_rows`` admission.
    """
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
    rekeyed = copy.deepcopy(bundle)
    old_access_id = str((rekeyed.get('provider_access') or {}).get('provider_access_id') or '')
    new_access_id = f'access_{provider_id}'
    rekeyed['provider'] = {
        **(rekeyed.get('provider') or {}),
        'provider_id': provider_id,
        'name': display_name,
        'scope': 'owner',
        'brand': brand,
    }
    rekeyed['provider_access'] = {
        **(rekeyed.get('provider_access') or {}),
        'provider_access_id': new_access_id,
        'provider_id': provider_id,
        'display_name': display_name,
        'enabled': True,
    }
    conn_map: dict[str, str] = {}
    new_connections = []
    for index, conn in enumerate(rekeyed.get('connections') or ()):
        old_id = str(conn.get('connection_id') or '')
        new_id = f'conn_{provider_id}_{index}'
        conn_map[old_id] = new_id
        updated = dict(conn)
        updated['connection_id'] = new_id
        updated['provider_access_id'] = new_access_id
        updated['priority'] = 100
        if index == 0 and base_url:
            updated['base_url'] = base_url
        new_connections.append(updated)
    rekeyed['connections'] = new_connections
    offering_map: dict[str, str] = {}
    new_offerings = []
    for index, off in enumerate(rekeyed.get('offerings') or ()):
        old_id = str(off.get('offering_id') or '')
        new_id = f'off_{provider_id}_{index}'
        offering_map[old_id] = new_id
        updated = dict(off)
        updated['offering_id'] = new_id
        updated['provider_access_id'] = new_access_id
        updated['priority'] = 100
        new_offerings.append(updated)
    rekeyed['offerings'] = new_offerings
    new_deployments = []
    for index, dep in enumerate(rekeyed.get('deployments') or ()):
        updated = dict(dep)
        updated['deployment_id'] = f'dep_{provider_id}_{index}'
        updated['offering_id'] = offering_map.get(str(dep.get('offering_id') or ''), dep.get('offering_id'))
        updated['connection_id'] = conn_map.get(str(dep.get('connection_id') or ''), dep.get('connection_id'))
        updated['priority'] = 100
        new_deployments.append(updated)
    rekeyed['deployments'] = new_deployments
    _ = old_access_id
    return rekeyed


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
    from lib.oauth.subscriptions import canonical_subscription_id

    canonical = canonical_subscription_id(provider)
    credit_pid = credit_provider_id(provider)
    rows_by_credential = {
        row.get('credential_id'): row for row in account_rows
        if canonical_subscription_id(row.get('provider') or '') == canonical
        and row.get('method') == CREDIT_ACCOUNT_METHOD
        and row.get('credential_id')
    }
    base_url = credit_base_url(document, provider)
    accounts = []
    for credential in plan_credentials(document, credit_pid):
        credential_id = str(credential.get('credential_id') or '')
        if not credential_id:
            continue
        metadata = rows_by_credential.get(credential_id) or {}
        accounts.append({
            'account_id': metadata.get('account_id')
            or account_id_for_credential(credit_pid, credential_id),
            'alias': str(metadata.get('alias') or ''),
            'status': 'authorized' if credential.get('enabled', True) else 'disabled',
            'method': CREDIT_ACCOUNT_METHOD,
            'credential_id': credential_id,
            'is_default': bool(metadata.get('is_default')),
            'key_hint': str(credential.get('key_hint') or ''),
            'expires_at': 0,
            'base_url': base_url,
        })
    accounts.sort(key=lambda row: (not row['is_default'], row['account_id']))
    return accounts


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