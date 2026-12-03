"""Explicit initial Codex supply admission from an account's observed catalog."""
from lib.model_routing.domain import ModelRoutingError
from lib.oauth._rust_bridge import call as _rust_call
from lib.oauth.accounts import SubscriptionAccounts


def restrict_to_observed_account(candidate, imported, fingerprint):
    updated = _rust_call('restrict_to_observed_account', {
        'candidate': candidate, 'imported': imported, 'fingerprint': str(fingerprint or ''),
    })
    candidate.clear()
    candidate.update(updated)


def admit_initial_codex_supply(repository, boundary, account_id, expected_revision):
    from lib.model_routing.model_defaults import official_model_directory
    from lib.oauth.codex_catalog import _fetch_catalog, _provider_models
    from lib.oauth.outbound import _managed_oauth_entry, _upsert_oauth_provider
    from lib.provider.provider_template_recipes import load_provider_templates

    accounts = SubscriptionAccounts(repository)
    current, rows = accounts._read(boundary, 'codex', expected_revision)
    if any(r['provider_id'] == 'oauth_codex' for r in current.document['providers']):
        raise ModelRoutingError('Codex supply is already configured', kind='subscription_account_supply_exists')
    row = accounts._find(rows, 'codex', account_id)
    binding = accounts.bind(boundary, 'codex', account_id)
    if binding.secret_reference != row['secret_reference']:
        raise ModelRoutingError('Subscription accounts changed', kind='model_routing_revision_conflict')
    subject = accounts.revalidate(binding)
    try:
        fetched = _fetch_catalog({}, user_id=str(boundary.owner_user_id), boundary=boundary,
                                 observed_revision=current.revision, account_binding=binding, account_repository=repository)
    except (RuntimeError, ValueError):
        raise ModelRoutingError('Codex account catalog unavailable', kind='subscription_account_supply_unavailable') from None
    ev = fetched.evidence
    if ev is None or ev.account_fingerprint != subject or ev.boundary != boundary or ev.observed_revision != current.revision:
        raise ModelRoutingError('No exact Codex catalog evidence was observed', kind='subscription_account_supply_unavailable')
    maintained = sorted({r['model_id'] for r in official_model_directory(
        [r for r in load_provider_templates() if r['key'] == 'openai' and r.get('category') == 'official'])
        if r['creator_id'] == 'openai'})
    matched = _rust_call('filter_maintained_codex_rows', {
        'rows': fetched.rows, 'maintained': maintained, 'visible_wires': sorted(ev.visible_wires),
    })
    models = _provider_models(matched)
    if not models:
        raise ModelRoutingError('No maintained Codex supply was observed', kind='subscription_account_supply_unavailable')
    accounts.revalidate(binding)
    _upsert_oauth_provider(_managed_oauth_entry('codex', '', observed_models=models),
                           owner_user_id=boundary.owner_user_id, tenant_id=boundary.tenant_id,
                           repository=repository, current=current, scoped_fingerprint=subject)
    return repository.get(boundary).revision
