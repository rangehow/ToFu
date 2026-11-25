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

from lib.model_routing.domain import ModelRoutingError

ACCOUNT_METHOD = 'api_key'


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


def merge_plan_provider(document: dict, provider: str) -> str:
    """Add one authored plan template to a caller-owned aggregate candidate.

    Returns the created ProviderAccess id. Every other collection is appended
    from the compiled template; catalog identities are merged insert-only.
    """
    from lib.model_routing.catalog_merge import merge_missing_catalog_entities
    from lib.provider.provider_template_recipes import (
        ProviderTemplateRecipeError, compile_provider_template_bundle)

    if plan_access(document, provider) is not None:
        raise ModelRoutingError('Subscription is already connected',
                                kind='subscription_account_exists')
    try:
        bundle = compile_provider_template_bundle(
            provider, official_directory=document.get('models') or [])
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


def verify_plan_key(provider: str, api_key: str) -> dict:
    """Prove the plan key reaches the subscription endpoint's model listing.

    Uses the shared discovery tranche (which applies the use-time egress
    guard). An empty listing is a rejection: a plan key that cannot name its
    own supply must not acquire routing credentials.
    """
    from lib.llm_dispatch.discovery import discover_models
    from lib.oauth.subscriptions import plan_subscription

    spec = plan_subscription(provider)
    if spec is None:
        raise ModelRoutingError('Unknown subscription', kind='subscription_account_unavailable')
    models = discover_models(_base_url(provider), api_key, quiet_not_found=True)
    if not models:
        raise ModelRoutingError('The plan key did not expose a model listing',
                                kind='subscription_account_key_rejected')
    return {'ok': True, 'model_count': len(models)}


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


__all__ = [
    'ACCOUNT_METHOD',
    'account_id_for_credential',
    'build_credential',
    'credential_for_account',
    'merge_plan_provider',
    'new_credential_id',
    'plan_access',
    'plan_account_rows',
    'plan_credentials',
    'secret_payload',
    'subject_fingerprint',
    'verify_plan_key',
]