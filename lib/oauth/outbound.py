"""lib/oauth/outbound.py — Use a logged-in subscription as an LLM provider.

All pure cloaking, header assembly, managed specs/entries, upsert preconditions,
and routing-sync collection merges execute in pure Rust via ``packages/tofu-oauth``.
"""
from __future__ import annotations

import copy

from lib.log import get_logger
from lib.oauth._rust_bridge import call as call_rust

logger = get_logger(__name__)
_CONST = call_rust('outbound_constants')

CLAUDE_CODE_IDENTITY: str = _CONST['CLAUDE_CODE_IDENTITY']
CLAUDE_CODE_VERSION: str = _CONST['CLAUDE_CODE_VERSION']
_CLAUDE_STAINLESS_PACKAGE_VERSION: str = _CONST['_CLAUDE_STAINLESS_PACKAGE_VERSION']
_CLAUDE_STAINLESS_RUNTIME_VERSION: str = _CONST['_CLAUDE_STAINLESS_RUNTIME_VERSION']
_CLAUDE_STAINLESS_OS: str = _CONST['_CLAUDE_STAINLESS_OS']
_CLAUDE_STAINLESS_ARCH: str = _CONST['_CLAUDE_STAINLESS_ARCH']
_CLAUDE_OAUTH_BETAS: tuple[str, ...] = tuple(_CONST['_CLAUDE_OAUTH_BETAS'])
_CLAUDE_TOOLS_BETA: str = _CONST['_CLAUDE_TOOLS_BETA']
_CODEX_ORIGINATOR: str = _CONST['_CODEX_ORIGINATOR']
CODEX_CLIENT_VERSION: str = _CONST['CODEX_CLIENT_VERSION']
_CODEX_USER_AGENT: str = _CONST['_CODEX_USER_AGENT']
_CLAUDE_USER_AGENT: str = _CONST['_CLAUDE_USER_AGENT']
OAUTH_PROVIDERS: tuple[str, ...] = tuple(_CONST['OAUTH_PROVIDERS'])
CLAUDE_CODE_STATIC_PROMPT: str = _CONST['CLAUDE_CODE_STATIC_PROMPT']
_BILLING_FP_SALT: str = _CONST['_BILLING_FP_SALT']
_BILLING_PREFIX: str = _CONST['_BILLING_PREFIX']
_OAUTH_SENTINEL_KEY: str = _CONST['_OAUTH_SENTINEL_KEY']
_MANAGED_SPECS: dict = _CONST['_MANAGED_SPECS']
_UPSERT_TRANSIENT_KINDS = frozenset({'model_routing_revision_conflict', 'model_routing_storage_integrity'})
_UPSERT_MAX_ATTEMPTS = 3


class _RustSessionIdCache:
    def clear(self) -> None:
        call_rust('claude_session_id_clear')

    def __len__(self) -> int:
        return int(call_rust('claude_session_id_len'))


_session_ids = _RustSessionIdCache()


def _compute_billing_fingerprint(message_text: str, version: str = CLAUDE_CODE_VERSION) -> str:
    return call_rust('compute_billing_fingerprint', {'message_text': message_text, 'version': version})


def _billing_header_text(fingerprint_source: str) -> str:
    return call_rust('billing_header_text', {'fingerprint_source': fingerprint_source})


def _session_id_for_token(token: str) -> str:
    return call_rust('claude_session_id_for_token', {'token': token or ''})


def apply_claude_cloak(body: dict) -> tuple[dict, dict]:
    res = call_rust('apply_claude_cloak', {'body': body})
    body.clear()
    body.update(res['body'])
    return body, res['reverse']


def restore_claude_tool_names(tool_calls: list, reverse: dict) -> None:
    if not reverse or not isinstance(tool_calls, list):
        return
    restored = call_rust('restore_claude_tool_names', {'tool_calls': tool_calls, 'reverse': reverse})
    for old, new in zip(tool_calls, restored):
        if isinstance(old, dict) and isinstance(new, dict):
            old_fn, new_fn = old.get('function'), new.get('function')
            if isinstance(old_fn, dict) and isinstance(new_fn, dict) and 'name' in new_fn:
                old_fn['name'] = new_fn['name']


def is_oauth_provider(oauth: str) -> bool:
    return oauth in OAUTH_PROVIDERS


def claude_oauth_url(url: str) -> str:
    return call_rust('claude_oauth_url', {'url': url})


def _merge_betas(existing: str, has_tools: bool = False) -> str:
    return call_rust('merge_betas', {'existing': existing or '', 'has_tools': bool(has_tools)})


def _codex_tier_models(plan_type: str) -> list:
    return call_rust('codex_tier_models', {'plan_type': plan_type or ''})


def resolve_oauth_request(oauth: str, body: dict, extra_headers: dict | None,
                          user_id: str = '', *, expected_account_id: str | None = None,
                          codex_account_fingerprints: tuple[str, ...] = (),
                          cache_affinity_key: str | None = None,
                          require_codex_account_proof: bool = False,
                          account_binding=None, account_repository=None):
    from lib.llm.llm_errors import SubscriptionCredentialUnavailableError, SubscriptionLoginRequiredError
    hdrs = dict(extra_headers or {})
    if account_binding is not None and (oauth != 'codex' or account_binding.provider != oauth
                                        or str(account_binding.boundary.owner_user_id) != user_id):
        raise SubscriptionCredentialUnavailableError(
            reason='credential_source_binding', credential_source='tofu_oauth', transient=False)
    if oauth == 'kimi':
        from lib.oauth.kimi import kimi_get_valid_token, kimi_identity_headers
        from lib.oauth.token_store import load_token
        token = kimi_get_valid_token(user_id=user_id)
        if not token:
            raise SubscriptionLoginRequiredError('Kimi Code subscription not logged in (no valid OAuth token)')
        hdrs.update(kimi_identity_headers(str((load_token('kimi') or {}).get('device_id') or '')))
        return token, hdrs, body
    if oauth == 'codex':
        from lib.llm import cache_affinity
        from lib.oauth.codex import codex_get_valid_token_snapshot
        from lib.oauth.codex_turn_state import turn_state
        from lib.oauth.codex_version import codex_client_version, codex_user_agent
        if account_binding is None:
            snapshot = codex_get_valid_token_snapshot(user_id=user_id)
        else:
            from lib.oauth.account_dispatch import resolve_codex_account_snapshot
            snapshot = resolve_codex_account_snapshot(account_binding, repository=account_repository)
            require_codex_account_proof = True
        if not snapshot:
            raise SubscriptionLoginRequiredError('Codex subscription not logged in (no valid OAuth token)')
        call_rust('validate_codex_account_proof', {
            'account_id': snapshot.account_id, 'bearer_account': snapshot.bearer_account_id,
            'expected_account_id': expected_account_id, 'codex_account_fingerprints': list(codex_account_fingerprints),
            'require_codex_account_proof': require_codex_account_proof,
        })
        cache_key = cache_affinity.cache_affinity_key(body) if cache_affinity_key is None else cache_affinity_key
        hdrs = call_rust('build_codex_headers', {
            'existing_headers': hdrs, 'model': str(body.get('model') or ''),
            'client_version': codex_client_version(), 'user_agent': codex_user_agent(),
            'affinity_id': cache_key or None, 'account_id': snapshot.account_id,
            'turn_state': turn_state(body.get('_task_id')) or '',
        })
        return snapshot.access_token, hdrs, body
    if oauth == 'claude':
        from lib.oauth.claude import claude_get_valid_token
        token = claude_get_valid_token(user_id=user_id)
        if not token:
            raise SubscriptionLoginRequiredError('Claude subscription not logged in (no valid OAuth token)')
        return token, call_rust('build_claude_headers', {
            'existing_headers': hdrs, 'has_tools': bool(body.get('tools')), 'token': token,
        }), body
    return None, hdrs, body


def _managed_oauth_entry(provider: str, plan_type: str = None, *, observed_models=None, boundary=None) -> dict:
    spec = _MANAGED_SPECS.get(provider)
    if not spec:
        return {}
    baseline, recipes = [], []
    if boundary:
        from lib.provider.subscription_catalog import load_last_good
        path = None
        if provider == 'codex':
            from lib.oauth.codex_catalog import _cache_path
            path = _cache_path() + '.static.json'
        baseline = list(load_last_good(boundary, provider, path=path) or ())
    if provider == 'codex':
        if plan_type is None:
            from lib.oauth.token_store import load_token
            plan_type = (load_token('codex') or {}).get('plan_type', '')
        from lib.oauth.codex_catalog import cached_codex_provider_models
        models = cached_codex_provider_models() if observed_models is None else observed_models
    else:
        models = None
        if provider == 'kimi' and not baseline:
            from lib.provider.provider_template_recipes import load_provider_templates
            tpl = next((r for r in load_provider_templates() if r['key'] == spec['roster_template']), None)
            recipes = list(tpl['offering_recipes']) if tpl else []
    return call_rust('build_managed_oauth_entry', {
        'provider': provider, 'plan_type': str(plan_type or ''),
        'observed_models': list(models) if models is not None else None,
        'has_observed_models': observed_models is not None,
        'baseline': baseline, 'template_recipes': recipes,
    }, sanitize=True)


def _activate_oauth_config_change() -> None:
    from lib.llm_dispatch import reset_dispatcher
    reset_dispatcher()


def _oauth_owner_boundary(owner_user_id: int | None, tenant_id: str | None = None):
    from lib.identity import PERSONAL_USER_ID, require_user_id
    from lib.model_routing import OwnerBoundary
    if owner_user_id is None:
        from runtime_guards import load_deployment_configuration
        if load_deployment_configuration().mode != 'personal':
            raise ValueError('OAuth model access requires an explicit owner in distributed mode')
        owner_user_id = PERSONAL_USER_ID
    return OwnerBoundary.create(require_user_id(owner_user_id, context='OAuth model-routing owner'), tenant_id)


def _merge_v2_catalog_entities(document: dict, imported: dict) -> None:
    from lib.model_routing.catalog_merge import merge_missing_catalog_entities
    merge_missing_catalog_entities(document, imported)


def _default_grant_new_codex_supply(previous, candidate, evidence):
    updated = call_rust('default_grant_new_codex_supply', {
        'previous': previous, 'candidate': candidate, 'account_fingerprint': evidence.account_fingerprint,
        'wires': sorted(evidence.wires), 'visible_wires': sorted(evidence.visible_wires),
    })
    candidate.clear()
    candidate.update(updated)


def _default_grant_new_subscription_supply(previous, candidate, plan_document, entry):
    from lib.model_routing.registration import prepare_registration_document
    if not entry.get('oauth') or entry.get('oauth') == 'codex':
        return
    admitted = prepare_registration_document(copy.deepcopy(candidate), previous=previous)
    updated = call_rust('default_grant_new_subscription_supply', {
        'previous': previous, 'candidate': candidate, 'admitted': admitted,
        'plan_document': plan_document, 'entry_id': entry['id'],
    })
    candidate.clear()
    candidate.update(updated)


def _admit_codex_registration(candidate, current, boundary):
    from lib.model_routing.registration import prepare_registration_document
    from lib.oauth.codex_baseline import baseline_codex_history
    from lib.oauth.codex_catalog import staged_codex_registration_evidence
    from lib.oauth.codex_history_runtime import apply_codex_history, has_complete_codex_history
    evidence = staged_codex_registration_evidence()
    if evidence is None or evidence.boundary != boundary or evidence.observed_revision != current.revision:
        return candidate
    admitted = prepare_registration_document(candidate, previous=current.document)
    if not current.document.get('codex_seen_history'):
        baseline_codex_history(admitted, account_fingerprint=evidence.account_fingerprint,
                               catalog_rows=[{'slug': w} for w in sorted(evidence.wires)], preserve_complete=True)
    if has_complete_codex_history(admitted, evidence.account_fingerprint):
        apply_codex_history(current.document, admitted, evidence)
        _default_grant_new_codex_supply(current.document, admitted, evidence)
    return admitted


def _preserve_codex_offering_ids(previous, incoming):
    updated = call_rust('preserve_codex_offering_ids', {'previous': previous, 'incoming': incoming})
    incoming.clear()
    incoming.update(updated)


def _cleanup_stale_secrets(repo, boundary, committed_doc, old_refs):
    from lib.model_routing.managed_provider import unreferenced_secret_references
    for ref in unreferenced_secret_references(committed_doc, old_refs):
        try:
            repo.delete_secret(boundary, ref)
        except Exception as exc:
            logger.warning('[OAuth] stale model-routing secret cleanup failed: %s', str(exc)[:300])


def _upsert_oauth_provider(entry: dict, *, owner_user_id: int | None, tenant_id: str | None,
                           repository=None, current=None, scoped_fingerprint=None) -> bool:
    from lib.llm_dispatch.config._pricing import MANAGED_TIER_TAGS
    from lib.model_routing import ModelRoutingError, ModelRoutingRepository, normalize_document, plan_legacy_migration
    from lib.model_routing.managed_provider import remove_provider_resources_in_place

    boundary = _oauth_owner_boundary(owner_user_id, tenant_id)
    repo, last_error = repository or ModelRoutingRepository(), None
    for _ in range(_UPSERT_MAX_ATTEMPTS):
        try:
            if current is None:
                current = repo.get(boundary)
            pre = call_rust('evaluate_oauth_upsert_preconditions', {
                'document': current.document, 'entry': entry,
                'has_scoped_fingerprint': scoped_fingerprint is not None,
            }, sanitize=True)
            if pre['skip']:
                return False
            directory = current.document['models']
            if pre['template_key']:
                from lib.model_routing.model_defaults import official_model_directory
                from lib.provider.provider_template_recipes import load_provider_templates
                missing = set(pre['missing_ids'])
                tpls = [r for r in load_provider_templates()
                        if r['key'] == pre['template_key'] and r.get('category') == 'official']
                directory = directory + [r for r in official_model_directory(tpls)
                                         if r['creator_id'] == pre['creator_id'] and r['model_id'] in missing]
            plan = plan_legacy_migration({'providers': [entry]}, official_directory=directory)
            if plan.blocking_issues:
                raise ModelRoutingError('; '.join(i.message for i in plan.blocking_issues),
                                        kind='oauth_model_routing_import_failed')
            is_codex_remote = entry.get('id') == 'oauth_codex' and entry.get('catalog_source') == 'remote_cache'
            if is_codex_remote:
                from lib.model_routing.catalog_merge import defer_incomplete_discovered_models
                defer_incomplete_discovered_models(plan.document, existing_models=current.document['models'])
                _preserve_codex_offering_ids(current.document, plan.document)
            candidate = copy.deepcopy(current.document)
            old_refs = remove_provider_resources_in_place(candidate, entry['id'])
            _merge_v2_catalog_entities(candidate, plan.document)
            candidate = call_rust('merge_managed_oauth_collections', {
                'current_document': current.document, 'plan_document': plan.document, 'candidate': candidate,
                'entry_id': entry['id'], 'entry_oauth': entry.get('oauth', ''),
                'managed_tier_tags': sorted(MANAGED_TIER_TAGS),
            })
            candidate['revision'] = current.revision
            if is_codex_remote:
                candidate = _admit_codex_registration(candidate, current, boundary)
            _default_grant_new_subscription_supply(current.document, candidate, plan.document, entry)
            if scoped_fingerprint is not None:
                from lib.oauth.scoped_catalog import restrict_to_observed_account
                restrict_to_observed_account(candidate, plan.document, scoped_fingerprint)
            normalized = normalize_document(candidate)
            if entry.get('id') == 'oauth_codex' and entry.get('oauth') == 'codex':
                from lib.oauth.codex_recreated_grants import suppress_recreated_codex_grants
                suppress_recreated_codex_grants(current.document, normalized)
            if normalized == current.document:
                return False
            for pending in plan._secrets:
                repo.put_secret(boundary, pending.plaintext, secret_reference=pending.secret_reference)
            committed = repo.compare_and_swap(boundary, normalized, expected_revision=current.revision)
            _cleanup_stale_secrets(repo, boundary, committed.document, old_refs)
            return True
        except ModelRoutingError as exc:
            if scoped_fingerprint is not None or exc.kind not in _UPSERT_TRANSIENT_KINDS:
                raise
            last_error, current = exc, None
    raise ModelRoutingError('model-routing aggregate kept changing during OAuth provider upsert',
                            kind='model_routing_revision_conflict') from last_error


def provision_oauth_provider(provider: str, plan_type: str = None, *, owner_user_id: int | None = None,
                             tenant_id: str | None = None, repository=None, current=None) -> bool:
    boundary = _oauth_owner_boundary(owner_user_id, tenant_id)
    entry = _managed_oauth_entry(provider, plan_type, boundary=boundary)
    if not entry:
        return False
    changed = _upsert_oauth_provider(entry, owner_user_id=owner_user_id, tenant_id=tenant_id,
                                     repository=repository, current=current)
    if changed:
        _activate_oauth_config_change()
        logger.info('[OAuth] Provisioned ProviderAccess %s (%d models)', entry['id'], len(entry['models']))
    return changed


def reconcile_oauth_providers(*, owner_user_id: int | None = None, tenant_id: str | None = None,
                              repository=None, stored_only: bool = False) -> dict:
    from lib.model_routing import ModelRoutingRepository
    from lib.oauth.token_store import load_token, token_snapshot
    if not stored_only:
        from lib.oauth.codex_shared_login import reconcile_shared_login
        reconcile_shared_login(owner_user_id=owner_user_id)
    boundary = _oauth_owner_boundary(owner_user_id, tenant_id)
    repo = repository or ModelRoutingRepository()
    with token_snapshot(stored_only=stored_only):
        plan = call_rust('plan_reconcile_oauth_providers', {
            'tokens': {p: load_token(p) or {} for p in OAUTH_PROVIDERS},
        }, sanitize=True)
        current, changed = repo.get(boundary), False
        for step in plan['actions']:
            if step['op'] == 'provision':
                step_changed = provision_oauth_provider(
                    step['provider'], plan_type=step.get('plan_type'),
                    owner_user_id=owner_user_id, tenant_id=tenant_id, repository=repo, current=current)
            elif step['op'] == 'deprovision':
                step_changed = deprovision_oauth_provider(
                    step['provider'], owner_user_id=owner_user_id, tenant_id=tenant_id, repository=repo, current=current)
            else:
                step_changed = False
            if step_changed:
                changed, current = True, repo.get(boundary)
        if changed:
            logger.info('[OAuth] Reconciled subscription ProviderAccess resources: %s',
                        ', '.join(plan['desired']) or '(none)')
        return managed_oauth_provider_statuses(
            owner_user_id=owner_user_id, tenant_id=tenant_id, repository=repo, authority=current)


def managed_oauth_provider_status(provider: str, *, owner_user_id: int | None = None,
                                  tenant_id: str | None = None, repository=None) -> dict:
    if provider not in _MANAGED_SPECS:
        return {'provider_ready': False, 'provider_id': '', 'model_ids': []}
    return managed_oauth_provider_statuses((provider,), owner_user_id=owner_user_id,
                                           tenant_id=tenant_id, repository=repository)[provider]


def managed_oauth_provider_statuses(providers=OAUTH_PROVIDERS, *, owner_user_id: int | None = None,
                                    tenant_id: str | None = None, repository=None, authority=None) -> dict:
    from lib.model_routing import ModelRoutingRepository
    from lib.model_routing.routing import RouteCandidateCompiler
    boundary = _oauth_owner_boundary(owner_user_id, tenant_id)
    repo = repository or ModelRoutingRepository()
    try:
        document = (authority if authority is not None else repo.get(boundary)).document
    except Exception as exc:
        logger.debug('[OAuth] model-routing status unavailable for owner=%s: %s', boundary.owner_user_id, str(exc)[:300])
        return call_rust('unavailable_oauth_statuses', {'providers': list(providers)})
    compiler = RouteCandidateCompiler(document)
    return {p: _managed_oauth_status(p, document, compiler) for p in providers}


def _managed_oauth_status(provider, document, compiler):
    from lib.model_routing.domain import NativeModelSelection, ProviderOfferingRef
    spec = _MANAGED_SPECS[provider]
    proj = call_rust('managed_oauth_status_projection', {'provider_id': spec['id'], 'document': document})
    ready = any(c.credential['kind'] == 'oauth' for oid in proj['offering_ids']
                for c in compiler.compile(NativeModelSelection(None, ProviderOfferingRef(spec['id'], oid))))
    status = {'provider_ready': ready, 'provider_id': spec['id'],
              'model_ids': proj['model_ids'], 'model_count': len(proj['model_ids'])}
    if provider == 'codex':
        from lib.oauth.codex_catalog import codex_catalog_status
        status.update(codex_catalog_status())
    return status


def deprovision_oauth_provider(provider: str, *, owner_user_id: int | None = None,
                               tenant_id: str | None = None, repository=None, current=None) -> bool:
    spec = _MANAGED_SPECS.get(provider)
    if not spec:
        return False
    from lib.model_routing import ModelRoutingRepository, normalize_document
    from lib.model_routing.managed_provider import remove_provider_resources_in_place
    boundary = _oauth_owner_boundary(owner_user_id, tenant_id)
    repo = repository or ModelRoutingRepository()
    current = repo.get(boundary) if current is None else current
    if provider == 'codex' and any(r.get('provider') == 'codex' for r in current.document.get('subscription_accounts', ())):
        return False
    candidate = copy.deepcopy(current.document)
    old_refs = remove_provider_resources_in_place(candidate, spec['id'])
    if candidate == current.document:
        return False
    candidate['revision'] = current.revision
    committed = repo.compare_and_swap(boundary, normalize_document(candidate), expected_revision=current.revision)
    _cleanup_stale_secrets(repo, boundary, committed.document, old_refs)
    if spec['id'] not in {r['provider_id'] for r in committed.document['providers']}:
        _activate_oauth_config_change()
        logger.info('[OAuth] Deprovisioned ProviderAccess %s', spec['id'])
    return True


__all__ = [
    'CLAUDE_CODE_IDENTITY', 'CLAUDE_CODE_STATIC_PROMPT', 'CLAUDE_CODE_VERSION', 'CODEX_CLIENT_VERSION',
    'OAUTH_PROVIDERS', 'apply_claude_cloak', 'is_oauth_provider', 'resolve_oauth_request',
    'restore_claude_tool_names', 'claude_oauth_url', 'provision_oauth_provider', 'reconcile_oauth_providers',
    'managed_oauth_provider_status', 'managed_oauth_provider_statuses', 'deprovision_oauth_provider',
]
