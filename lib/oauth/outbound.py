"""lib/oauth/outbound.py — Use a logged-in subscription as an LLM provider.

Pure cloaking, billing fingerprint, header assembly, managed provider specs,
and routing-sync collection merges are executed in pure Rust via
``packages/tofu-oauth`` (``tofu-oauth-cli``). This module owns only live
token resolution, model-routing repository I/O, and dispatcher activation.
"""

from __future__ import annotations

import copy

from lib.log import get_logger
from lib.oauth._rust_bridge import call as call_rust

logger = get_logger(__name__)

_CONST = call_rust('outbound_constants')

#: Exact literal the Claude Messages API requires as the first system block
#: when authenticating with a Claude-Code subscription OAuth token.
CLAUDE_CODE_IDENTITY: str = _CONST['CLAUDE_CODE_IDENTITY']

#: Claude Code version the whole cloaking spec is pinned to.
CLAUDE_CODE_VERSION: str = _CONST['CLAUDE_CODE_VERSION']

#: X-Stainless device-profile kit (Claude Code 2.1.220).
_CLAUDE_STAINLESS_PACKAGE_VERSION: str = _CONST['_CLAUDE_STAINLESS_PACKAGE_VERSION']
_CLAUDE_STAINLESS_RUNTIME_VERSION: str = _CONST['_CLAUDE_STAINLESS_RUNTIME_VERSION']
_CLAUDE_STAINLESS_OS: str = _CONST['_CLAUDE_STAINLESS_OS']
_CLAUDE_STAINLESS_ARCH: str = _CONST['_CLAUDE_STAINLESS_ARCH']

#: Mandatory beta flags for the subscription-OAuth path, in wire order.
_CLAUDE_OAUTH_BETAS: tuple[str, ...] = tuple(_CONST['_CLAUDE_OAUTH_BETAS'])

#: Emitted only when the request carries tools.
_CLAUDE_TOOLS_BETA: str = _CONST['_CLAUDE_TOOLS_BETA']

#: Codex originator / floor version / User-Agent.
_CODEX_ORIGINATOR: str = _CONST['_CODEX_ORIGINATOR']
CODEX_CLIENT_VERSION: str = _CONST['CODEX_CLIENT_VERSION']
_CODEX_USER_AGENT: str = _CONST['_CODEX_USER_AGENT']
_CLAUDE_USER_AGENT: str = _CONST['_CLAUDE_USER_AGENT']

#: Provider-config ``oauth`` values this module knows how to bridge.
OAUTH_PROVIDERS: tuple[str, ...] = tuple(_CONST['OAUTH_PROVIDERS'])

#: system[2] of the cloaked request (verbatim Claude Code static prompt).
CLAUDE_CODE_STATIC_PROMPT: str = _CONST['CLAUDE_CODE_STATIC_PROMPT']

#: Billing header salt and prefix.
_BILLING_FP_SALT: str = _CONST['_BILLING_FP_SALT']
_BILLING_PREFIX: str = _CONST['_BILLING_PREFIX']

#: Compatibility marker inside the one-way legacy-plan compiler.
_OAUTH_SENTINEL_KEY: str = _CONST['_OAUTH_SENTINEL_KEY']

#: OAuth provider id → facts used to compile the managed v2 bundle.
_MANAGED_SPECS: dict = _CONST['_MANAGED_SPECS']


class _RustSessionIdCache:
    """Proxy over the bounded per-token Claude session-id cache in Rust."""

    def clear(self) -> None:
        call_rust('claude_session_id_clear')

    def __len__(self) -> int:
        return int(call_rust('claude_session_id_len'))


_session_ids = _RustSessionIdCache()


def _compute_billing_fingerprint(message_text: str, version: str = CLAUDE_CODE_VERSION) -> str:
    """Reproduce Claude Code's 3-char build fingerprint via Rust."""
    return call_rust('compute_billing_fingerprint', {
        'message_text': message_text,
        'version': version,
    })


def _billing_header_text(fingerprint_source: str) -> str:
    """Build the ``x-anthropic-billing-header`` system[0] text block via Rust."""
    return call_rust('billing_header_text', {'fingerprint_source': fingerprint_source})


def _session_id_for_token(token: str) -> str:
    return call_rust('claude_session_id_for_token', {'token': token or ''})


def apply_claude_cloak(body: dict) -> tuple[dict, dict]:
    """Apply the Claude Code 2026 cloaking spec to an Anthropic-shaped body."""
    res = call_rust('apply_claude_cloak', {'body': body})
    body.clear()
    body.update(res['body'])
    return body, res['reverse']


def restore_claude_tool_names(tool_calls: list, reverse: dict) -> None:
    """Restore original tool names on OpenAI-shaped response tool_calls."""
    if not reverse or not isinstance(tool_calls, list):
        return
    restored = call_rust('restore_claude_tool_names', {
        'tool_calls': tool_calls,
        'reverse': reverse,
    })
    for old, new in zip(tool_calls, restored):
        if isinstance(old, dict) and isinstance(new, dict):
            old_fn = old.get('function')
            new_fn = new.get('function')
            if isinstance(old_fn, dict) and isinstance(new_fn, dict) and 'name' in new_fn:
                old_fn['name'] = new_fn['name']


def is_oauth_provider(oauth: str) -> bool:
    """True when ``oauth`` names a subscription provider we can bridge."""
    return oauth in OAUTH_PROVIDERS


def resolve_oauth_request(oauth: str, body: dict, extra_headers: dict | None,
                          user_id: str = '', *, expected_account_id: str | None = None,
                          codex_account_fingerprints: tuple[str, ...] = (),
                          cache_affinity_key: str | None = None,
                          require_codex_account_proof: bool = False,
                          account_binding=None, account_repository=None):
    """Resolve the live token + identity headers for a slot."""
    from lib.llm.llm_errors import SubscriptionLoginRequiredError
    hdrs = dict(extra_headers or {})

    if account_binding is not None and (oauth != 'codex' or account_binding.provider != oauth
            or str(account_binding.boundary.owner_user_id) != user_id):
        from lib.llm.llm_errors import SubscriptionCredentialUnavailableError
        raise SubscriptionCredentialUnavailableError(reason='credential_source_binding',
                                                     credential_source='tofu_oauth', transient=False)

    if oauth == 'kimi':
        from lib.oauth.kimi import kimi_get_valid_token, kimi_identity_headers
        from lib.oauth.token_store import load_token
        token = kimi_get_valid_token(user_id=user_id)
        if not token:
            raise SubscriptionLoginRequiredError(
                'Kimi Code subscription not logged in (no valid OAuth token)')
        device_id = str((load_token('kimi') or {}).get('device_id') or '')
        hdrs.update(kimi_identity_headers(device_id))
        return token, hdrs, body

    if oauth == 'codex':
        from lib.oauth.codex import codex_get_valid_token_snapshot
        if account_binding is None:
            snapshot = codex_get_valid_token_snapshot(user_id=user_id)
        else:
            from lib.oauth.account_dispatch import resolve_codex_account_snapshot
            snapshot = resolve_codex_account_snapshot(account_binding, repository=account_repository)
            require_codex_account_proof = True
        if not snapshot:
            raise SubscriptionLoginRequiredError('Codex subscription not logged in '
                               '(no valid OAuth token)')
        token, account_id = snapshot.access_token, snapshot.account_id
        bearer_account = snapshot.bearer_account_id
        call_rust('validate_codex_account_proof', {
            'account_id': account_id,
            'bearer_account': bearer_account,
            'expected_account_id': expected_account_id,
            'codex_account_fingerprints': list(codex_account_fingerprints),
            'require_codex_account_proof': require_codex_account_proof,
        })
        from lib.oauth.codex_version import codex_client_version, codex_user_agent
        from lib.llm import cache_affinity
        cache_key = (cache_affinity.cache_affinity_key(body)
                     if cache_affinity_key is None else cache_affinity_key)
        from lib.oauth.codex_turn_state import turn_state
        routing_state = turn_state(body.get('_task_id'))
        hdrs = call_rust('build_codex_headers', {
            'existing_headers': hdrs,
            'model': str(body.get('model') or ''),
            'client_version': codex_client_version(),
            'user_agent': codex_user_agent(),
            'affinity_id': cache_key or None,
            'account_id': account_id,
            'turn_state': routing_state or '',
        })
        return token, hdrs, body

    if oauth == 'claude':
        from lib.oauth.claude import claude_get_valid_token
        token = claude_get_valid_token(user_id=user_id)
        if not token:
            raise SubscriptionLoginRequiredError('Claude subscription not logged in '
                               '(no valid OAuth token)')
        hdrs = call_rust('build_claude_headers', {
            'existing_headers': hdrs,
            'has_tools': bool(body.get('tools')),
            'token': token,
        })
        return token, hdrs, body

    return None, hdrs, body


def claude_oauth_url(url: str) -> str:
    """Append the ``?beta=true`` query the Claude-Code OAuth path expects."""
    return call_rust('claude_oauth_url', {'url': url})


def _merge_betas(existing: str, has_tools: bool = False) -> str:
    """Assemble the Claude Code 2.1.220 beta baseline in wire order."""
    return call_rust('merge_betas', {
        'existing': existing or '',
        'has_tools': bool(has_tools),
    })


def _codex_tier_models(plan_type: str) -> list:
    """Map a ``chatgpt_plan_type`` to its model table (unknown → pro)."""
    return call_rust('codex_tier_models', {'plan_type': plan_type or ''})


def _managed_oauth_entry(provider: str, plan_type: str = None, *,
                         observed_models=None, boundary=None) -> dict:
    """Build the authoritative server-owned provider projection."""
    spec = _MANAGED_SPECS.get(provider)
    if not spec:
        return {}
    from lib.provider.subscription_catalog import load_last_good
    if boundary:
        path = None
        if provider == 'codex':
            from lib.oauth.codex_catalog import _cache_path
            path = _cache_path() + '.static.json'
        baseline = copy.deepcopy(load_last_good(boundary, provider, path=path))
    else:
        baseline = []

    if provider == 'codex':
        if plan_type is None:
            from lib.oauth.token_store import load_token
            stored = load_token('codex') or {}
            plan_type = stored.get('plan_type', '')
        from lib.oauth.codex_catalog import cached_codex_provider_models
        models = cached_codex_provider_models() if observed_models is None else observed_models
        catalog_source = 'remote_cache' if models else 'static_fallback'
        if not models:
            models = copy.deepcopy(baseline)
            catalog_source = 'remote_cache' if models else 'static_fallback'
        if not models:
            models = [{
                'model_id': mid,
                'capabilities': ['text', 'vision'],
                'catalog_visibility': ('hide' if mid == 'codex-auto-review'
                                       else 'list'),
            } for mid in _codex_tier_models(plan_type)]
    elif provider == 'kimi':
        from lib.provider.provider_template_recipes import load_provider_templates
        template = next((row for row in load_provider_templates()
                         if row['key'] == spec['roster_template']), None)
        models = copy.deepcopy(baseline) or (
            copy.deepcopy(template['offering_recipes']) if template else [])
        catalog_source = 'template'
    else:
        models = copy.deepcopy(baseline) or copy.deepcopy(spec['models'])
        catalog_source = 'static'

    return {
        'id': spec['id'],
        'name': spec['name'],
        'base_url': spec['base_url'],
        'brand': 'oauth',
        'enabled': True,
        'oauth': provider,
        'api_keys': [_OAUTH_SENTINEL_KEY],
        'protocol': spec.get('protocol', ''),
        **({'responses_profile': 'codex'} if provider == 'codex' and observed_models is not None else {}),
        'thinking_format': spec.get('thinking_format', ''),
        'catalog_source': catalog_source,
        'models': [dict(m, stream_only=spec.get('stream_only', False))
                   for m in models],
    }


def _activate_oauth_config_change() -> None:
    from lib.llm_dispatch import reset_dispatcher

    reset_dispatcher()


def _oauth_owner_boundary(
    owner_user_id: int | None,
    tenant_id: str | None = None,
):
    """Resolve the explicit owner, with a personal-mode-only legacy caller seam."""
    from lib.identity import PERSONAL_USER_ID, require_user_id
    from lib.model_routing import OwnerBoundary

    if owner_user_id is None:
        from runtime_guards import load_deployment_configuration
        deployment = load_deployment_configuration()
        if deployment.mode != 'personal':
            raise ValueError(
                'OAuth model access requires an explicit owner in distributed mode')
        owner_user_id = PERSONAL_USER_ID
    return OwnerBoundary.create(
        require_user_id(owner_user_id, context='OAuth model-routing owner'),
        tenant_id,
    )


def _merge_v2_catalog_entities(document: dict, imported: dict) -> None:
    from lib.model_routing.catalog_merge import merge_missing_catalog_entities
    merge_missing_catalog_entities(document, imported)


_UPSERT_TRANSIENT_KINDS = frozenset({
    'model_routing_revision_conflict',
    'model_routing_storage_integrity',
})
_UPSERT_MAX_ATTEMPTS = 3


def _default_grant_new_codex_supply(previous, candidate, evidence):
    """Grant novel, ready subscription wires to the observed bearer account."""
    updated = call_rust('default_grant_new_codex_supply', {
        'previous': previous,
        'candidate': candidate,
        'account_fingerprint': evidence.account_fingerprint,
        'wires': sorted(evidence.wires),
        'visible_wires': sorted(evidence.visible_wires),
    })
    candidate.clear()
    candidate.update(updated)


def _default_grant_new_subscription_supply(previous, candidate, plan_document, entry):
    """Default-enable newly admitted non-Codex supply under owner CAS."""
    from lib.model_routing.registration import prepare_registration_document

    if not entry.get('oauth') or entry.get('oauth') == 'codex':
        return
    admitted = prepare_registration_document(copy.deepcopy(candidate), previous=previous)
    updated = call_rust('default_grant_new_subscription_supply', {
        'previous': previous,
        'candidate': candidate,
        'admitted': admitted,
        'plan_document': plan_document,
        'entry_id': entry['id'],
    })
    candidate.clear()
    candidate.update(updated)


def _admit_codex_registration(candidate, current, boundary):
    from lib.model_routing.registration import prepare_registration_document
    from lib.oauth.codex_baseline import baseline_codex_history
    from lib.oauth.codex_catalog import staged_codex_registration_evidence
    from lib.oauth.codex_history_runtime import apply_codex_history, has_complete_codex_history

    evidence = staged_codex_registration_evidence()
    if (evidence is None or evidence.boundary != boundary
            or evidence.observed_revision != current.revision):
        return candidate
    admitted = prepare_registration_document(candidate, previous=current.document)
    if not current.document.get('codex_seen_history'):
        baseline_codex_history(
            admitted, account_fingerprint=evidence.account_fingerprint,
            catalog_rows=[{'slug': wire} for wire in sorted(evidence.wires)],
            preserve_complete=True)
    if has_complete_codex_history(admitted, evidence.account_fingerprint):
        apply_codex_history(current.document, admitted, evidence)
        _default_grant_new_codex_supply(current.document, admitted, evidence)
    return admitted


def _preserve_codex_offering_ids(previous, incoming):
    """Keep owner policy and selections across verified pending -> confirmed binding."""
    updated = call_rust('preserve_codex_offering_ids', {
        'previous': previous,
        'incoming': incoming,
    })
    incoming.clear()
    incoming.update(updated)


def _upsert_oauth_provider(
    entry: dict,
    *,
    owner_user_id: int | None,
    tenant_id: str | None,
    repository=None,
    current=None,
    scoped_fingerprint=None,
) -> bool:
    """Replace one OAuth ProviderAccess inside the sole v2 authority."""
    from lib.model_routing import (
        ModelRoutingError,
        ModelRoutingRepository,
        normalize_document,
        plan_legacy_migration,
    )
    from lib.model_routing.managed_provider import (
        remove_provider_resources_in_place,
        unreferenced_secret_references,
    )
    from lib.llm_dispatch.config._pricing import MANAGED_TIER_TAGS

    boundary = _oauth_owner_boundary(owner_user_id, tenant_id)
    repo = repository or ModelRoutingRepository()
    last_error: ModelRoutingError | None = None
    for _attempt in range(_UPSERT_MAX_ATTEMPTS):
        try:
            if current is None:
                current = repo.get(boundary)
            if (scoped_fingerprint is None and entry.get('id') == 'oauth_codex'
                    and any(row.get('provider') == 'codex' for row in
                            current.document.get('subscription_accounts', ()))):
                return False
            if (entry.get('id') == 'oauth_codex'
                    and entry.get('catalog_source') == 'static_fallback'
                    and any(row['provider_id'] == 'oauth_codex'
                            for row in current.document['provider_accesses'])):
                return False
            directory = current.document['models']
            if entry.get('id') == 'oauth_kimi':
                known_ids = {r['model_id'] for r in directory if r['creator_id'] == 'moonshot'}
                missing_ids = {r['model_id'] for r in entry['models']} - known_ids
                if missing_ids:
                    from lib.model_routing.model_defaults import official_model_directory
                    from lib.provider.provider_template_recipes import load_provider_templates
                    templates = [r for r in load_provider_templates() if r['key'] == 'kimi' and r.get('category') == 'official']
                    directory = directory + [r for r in official_model_directory(templates)
                        if r['creator_id'] == 'moonshot' and r['model_id'] in missing_ids]
            if entry.get('id') == 'oauth_codex' and entry.get('catalog_source') == 'remote_cache':
                known_ids = {r['model_id'] for r in directory if r['creator_id'] == 'openai'}
                missing_ids = {r['model_id'] for r in entry['models']} - known_ids
                if missing_ids:
                    from lib.model_routing.model_defaults import official_model_directory
                    from lib.provider.provider_template_recipes import load_provider_templates
                    templates = [r for r in load_provider_templates() if r['key'] == 'openai' and r.get('category') == 'official']
                    directory = directory + [r for r in official_model_directory(templates)
                        if r['creator_id'] == 'openai' and r['model_id'] in missing_ids]
            plan = plan_legacy_migration({'providers': [entry]}, official_directory=directory)
            if plan.blocking_issues:
                raise ModelRoutingError(
                    '; '.join(issue.message for issue in plan.blocking_issues),
                    kind='oauth_model_routing_import_failed',
                )
            if entry.get('id') == 'oauth_codex' and entry.get('catalog_source') == 'remote_cache':
                from lib.model_routing.catalog_merge import defer_incomplete_discovered_models
                defer_incomplete_discovered_models(plan.document, existing_models=current.document['models'])
                _preserve_codex_offering_ids(current.document, plan.document)
            candidate = copy.deepcopy(current.document)
            old_secret_references = remove_provider_resources_in_place(candidate, entry['id'])
            _merge_v2_catalog_entities(candidate, plan.document)
            candidate = call_rust('merge_managed_oauth_collections', {
                'current_document': current.document,
                'plan_document': plan.document,
                'candidate': candidate,
                'entry_id': entry['id'],
                'entry_oauth': entry.get('oauth', ''),
                'managed_tier_tags': sorted(MANAGED_TIER_TAGS),
            })
            candidate['revision'] = current.revision
            if entry.get('id') == 'oauth_codex' and entry.get('catalog_source') == 'remote_cache':
                candidate = _admit_codex_registration(candidate, current, boundary)
            _default_grant_new_subscription_supply(
                current.document, candidate, plan.document, entry)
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
                repo.put_secret(
                    boundary,
                    pending.plaintext,
                    secret_reference=pending.secret_reference,
                )
            committed = repo.compare_and_swap(
                boundary, normalized, expected_revision=current.revision)
            for reference in unreferenced_secret_references(
                committed.document, old_secret_references,
            ):
                try:
                    repo.delete_secret(boundary, reference)
                except Exception as exc:
                    logger.warning(
                        '[OAuth] stale model-routing secret cleanup failed: %s',
                        str(exc)[:300],
                    )
            return True
        except ModelRoutingError as exc:
            if scoped_fingerprint is not None or exc.kind not in _UPSERT_TRANSIENT_KINDS:
                raise
            last_error = exc
            current = None
    raise ModelRoutingError(
        'model-routing aggregate kept changing during OAuth provider upsert',
        kind='model_routing_revision_conflict',
    ) from last_error


def provision_oauth_provider(
    provider: str,
    plan_type: str = None,
    *,
    owner_user_id: int | None = None,
    tenant_id: str | None = None,
    repository=None,
    current=None,
) -> bool:
    """Add or refresh one subscription ProviderAccess in model-routing v2."""
    boundary = _oauth_owner_boundary(owner_user_id, tenant_id)
    entry = _managed_oauth_entry(provider, plan_type, boundary=boundary)
    if not entry:
        return False
    changed = _upsert_oauth_provider(
        entry,
        owner_user_id=owner_user_id,
        tenant_id=tenant_id,
        repository=repository,
        current=current,
    )
    if changed:
        _activate_oauth_config_change()
        logger.info('[OAuth] Provisioned ProviderAccess %s (%d models)',
                    entry['id'], len(entry['models']))
    return changed


def reconcile_oauth_providers(
    *,
    owner_user_id: int | None = None,
    tenant_id: str | None = None,
    repository=None,
    stored_only: bool = False,
) -> dict:
    """Repair token-to-ProviderAccess drift for direct OAuth logins."""
    from lib.model_routing import ModelRoutingRepository
    from lib.oauth.token_store import load_token, token_snapshot

    if not stored_only:
        from lib.oauth.codex_shared_login import reconcile_shared_login
        reconcile_shared_login(owner_user_id=owner_user_id)

    boundary = _oauth_owner_boundary(owner_user_id, tenant_id)
    repo = repository or ModelRoutingRepository()
    with token_snapshot(stored_only=stored_only):
        tokens = {provider: load_token(provider) or {}
                  for provider in OAUTH_PROVIDERS}
        desired = [provider for provider in OAUTH_PROVIDERS
                   if tokens[provider].get('access_token')]
        current = repo.get(boundary)
        changed = False
        for provider in OAUTH_PROVIDERS:
            if provider in desired:
                step_changed = provision_oauth_provider(
                    provider,
                    plan_type=tokens[provider].get('plan_type'),
                    owner_user_id=owner_user_id,
                    tenant_id=tenant_id,
                    repository=repo,
                    current=current,
                )
            else:
                if provider == 'codex' and tokens[provider].get('codex_shared_reference'):
                    continue
                step_changed = deprovision_oauth_provider(
                    provider,
                    owner_user_id=owner_user_id,
                    tenant_id=tenant_id,
                    repository=repo,
                    current=current,
                )
            if step_changed:
                changed = True
                current = repo.get(boundary)
        if changed:
            logger.info('[OAuth] Reconciled subscription ProviderAccess resources: %s',
                        ', '.join(sorted(desired)) or '(none)')
        return managed_oauth_provider_statuses(
            owner_user_id=owner_user_id, tenant_id=tenant_id, repository=repo,
            authority=current)


def managed_oauth_provider_status(
    provider: str,
    *,
    owner_user_id: int | None = None,
    tenant_id: str | None = None,
    repository=None,
) -> dict:
    """Read-only readiness projection used by the OAuth status UI."""
    spec = _MANAGED_SPECS.get(provider)
    if not spec:
        return {'provider_ready': False, 'provider_id': '', 'model_ids': []}
    return managed_oauth_provider_statuses(
        (provider,), owner_user_id=owner_user_id,
        tenant_id=tenant_id, repository=repository)[provider]


def managed_oauth_provider_statuses(
    providers=OAUTH_PROVIDERS,
    *,
    owner_user_id: int | None = None,
    tenant_id: str | None = None,
    repository=None,
    authority=None,
) -> dict:
    """Project supported provider cards from one request-owned routing revision."""
    from lib.model_routing import ModelRoutingRepository
    from lib.model_routing.routing import RouteCandidateCompiler

    boundary = _oauth_owner_boundary(owner_user_id, tenant_id)
    repo = repository or ModelRoutingRepository()
    try:
        document = (authority if authority is not None
                    else repo.get(boundary)).document
    except Exception as exc:
        logger.debug(
            '[OAuth] model-routing status unavailable for owner=%s: %s',
            boundary.owner_user_id,
            str(exc)[:300],
        )
        return {provider: {
            'provider_ready': False,
            'provider_id': _MANAGED_SPECS[provider]['id'],
            'model_ids': [],
            'model_count': 0,
        } for provider in providers}
    compiler = RouteCandidateCompiler(document)
    return {provider: _managed_oauth_status(provider, document, compiler)
            for provider in providers}


def _managed_oauth_status(provider, document, compiler):
    from lib.model_routing.domain import NativeModelSelection, ProviderOfferingRef

    spec = _MANAGED_SPECS[provider]
    proj = call_rust('managed_oauth_status_projection', {
        'provider_id': spec['id'],
        'document': document,
    })
    ready = any(
        candidate.credential['kind'] == 'oauth'
        for offering_id in proj['offering_ids']
        for candidate in compiler.compile(NativeModelSelection(
            None, ProviderOfferingRef(spec['id'], offering_id)))
    )
    status = {
        'provider_ready': ready,
        'provider_id': spec['id'],
        'model_ids': proj['model_ids'],
        'model_count': len(proj['model_ids']),
    }
    if provider == 'codex':
        from lib.oauth.codex_catalog import codex_catalog_status
        status.update(codex_catalog_status())
    return status


def deprovision_oauth_provider(
    provider: str,
    *,
    owner_user_id: int | None = None,
    tenant_id: str | None = None,
    repository=None,
    current=None,
) -> bool:
    """Remove the subscription ProviderAccess for an owner (logout)."""
    spec = _MANAGED_SPECS.get(provider)
    if not spec:
        return False
    from lib.model_routing import ModelRoutingRepository, normalize_document
    from lib.model_routing.managed_provider import (
        remove_provider_resources_in_place,
        unreferenced_secret_references,
    )

    boundary = _oauth_owner_boundary(owner_user_id, tenant_id)
    repo = repository or ModelRoutingRepository()
    if current is None:
        current = repo.get(boundary)
    if provider == 'codex' and any(
            row.get('provider') == 'codex'
            for row in current.document.get('subscription_accounts', ())):
        return False
    candidate = copy.deepcopy(current.document)
    secret_references = remove_provider_resources_in_place(candidate, spec['id'])
    if candidate == current.document:
        return False
    candidate['revision'] = current.revision
    committed = repo.compare_and_swap(
        boundary,
        normalize_document(candidate),
        expected_revision=current.revision,
    )
    for reference in unreferenced_secret_references(
        committed.document, secret_references,
    ):
        try:
            repo.delete_secret(boundary, reference)
        except Exception as exc:
            logger.warning(
                '[OAuth] stale model-routing secret cleanup failed: %s',
                str(exc)[:300],
            )
    if spec['id'] not in {
        row['provider_id'] for row in committed.document['providers']
    }:
        _activate_oauth_config_change()
        logger.info('[OAuth] Deprovisioned ProviderAccess %s', spec['id'])
    return True


__all__ = [
    'CLAUDE_CODE_IDENTITY',
    'CLAUDE_CODE_STATIC_PROMPT',
    'CLAUDE_CODE_VERSION',
    'CODEX_CLIENT_VERSION',
    'OAUTH_PROVIDERS',
    'apply_claude_cloak',
    'is_oauth_provider',
    'resolve_oauth_request',
    'restore_claude_tool_names',
    'claude_oauth_url',
    'provision_oauth_provider',
    'reconcile_oauth_providers',
    'managed_oauth_provider_status',
    'managed_oauth_provider_statuses',
    'deprovision_oauth_provider',
]
