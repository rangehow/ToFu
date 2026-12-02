"""Owner-wide auxiliary summary selection, independent of the parent family.

The shared compiler owns eligibility. AA/declarations/reference cost rank usable
routes, never authorize them. Billing class orders them first: organization-billed
paid APIs, then the owner's own subscription/OAuth/local resources. Discovery is
secret-free; dispatch binds one witness. The route is optional work: selection
skips credentials its strict billing-stop admission refuses, and its dispatch
runs under that admission (``SummaryTransport``).
"""
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._summary_routing import (
    _number, _tokens, _project_cost, _project_route_cost)
from lib.model_routing.dispatch_adapter import (
    candidate_route_identity as route_identity, issued_route_identity)

_RESOURCE_KINDS = {'oauth', 'subscription', 'local_identity'}
_RANKING = 'paid_api_then_resource_cost_aa'


def candidate_capacity(candidate, input_tokens, capacity_output_tokens):
    from lib.context_limits import resolve_learned_context_limit
    from lib.model_info import _clamp_route_max_tokens, _route_output_limit_key
    from lib.model_routing.inference import candidate_inference_metadata
    window = _tokens(candidate_inference_metadata(candidate).get('context_window'))
    ceiling = _clamp_route_max_tokens(
        candidate.model['model_id'], capacity_output_tokens,
        route_key=_route_output_limit_key(
            provider_id=candidate.provider_id,
            offering_id=candidate.offering['offering_id'],
            deployment_id=candidate.deployment['deployment_id'],
            protocol=candidate.connection['protocol'], model=candidate.model['model_id']),
        declared_limit=int(candidate.deployment.get('max_output_tokens') or 0))
    if not window:
        return 0
    window = resolve_learned_context_limit(candidate.provider_id, candidate.model['model_id'], window)
    return max(0, min(capacity_output_tokens, ceiling, window - input_tokens))


def credential_route_exclusion(group, *, owner, tenant):
    """Private request-local dependency witness; never receipt or health data.

    Equal encrypted references share the same envelope, even across model IDs.
    The materialized Codex binding selects one existing outbound login resolver;
    provider names, credential kinds and diagnostic source labels do not.
    """
    return {
        'owner': owner, 'tenant': str(tenant or ''),
        'credentialIds': frozenset(candidate.credential['credential_id']
                                   for candidate in group.candidates),
        'secretReferences': frozenset(candidate.credential['secret_reference']
            for candidate in group.candidates if candidate.credential['secret_reference']),
        'resolver': 'codex' if group.primary.slot.oauth == 'codex' else '',
    }


def _serialize_exclusions(excluded_routes):
    return [
        {
            'owner': ex['owner'],
            'tenant': str(ex['tenant']),
            'credentialIds': list(ex.get('credentialIds') or ()),
            'secretReferences': list(ex.get('secretReferences') or ()),
            'resolver': str(ex.get('resolver') or ''),
        }
        for ex in excluded_routes
    ]


def candidate_credential_excluded(candidate, excluded_routes, *, owner, tenant):
    if not excluded_routes:
        return False
    credential = candidate.credential
    return bool(_rust_bridge.call('routing_aux_cred_excluded', {
        'owner': owner,
        'tenant': str(tenant or ''),
        'cred_id': str(credential.get('credential_id') or ''),
        'secret_ref': str(credential.get('secret_reference') or ''),
        'exclusions': _serialize_exclusions(excluded_routes),
    }))


def group_credential_excluded(group, excluded_routes, *, owner, tenant):
    """Check aliases whose actual resolver is knowable only after minting."""
    if not excluded_routes:
        return False
    return bool(_rust_bridge.call('routing_aux_group_excluded', {
        'owner': owner,
        'tenant': str(tenant or ''),
        'primary_oauth': str(group.primary.slot.oauth or ''),
        'exclusions': _serialize_exclusions(excluded_routes),
    }))


def record_auxiliary_route_success(group, *, owner, tenant):
    """A completed summary proves the group's exact route healthy again."""
    from lib.model_routing.health import existing_owner_health_registry
    health = existing_owner_health_registry(owner, tenant)
    if health is not None:
        for candidate in group.candidates:
            health.record_success(candidate)


def _exhausted_auxiliary_supply(result, revision, parent_route_identities):
    result['reason'] = 'no_qualified_authorized_auxiliary_route'
    if parent_route_identities:
        result['_exhaustedAuxiliarySupply'] = (revision, parent_route_identities)
    return result


def select_auxiliary_route(result, profiles, *, owner, tenant, input_tokens,
                           output_tokens, capacity_output_tokens, subscription_main=True,
                           main_cost=None, parent_offering_ids=(), parent_route_identities=(),
                           excluded_routes=(), excluded_route_identities=(), main_serves_summary=False):
    from lib.model_routing import (ModelRoutingRepository, OwnerBoundary,
                                   NativeModelSelection, RoutePolicy)
    from lib.model_routing.routing import RouteCandidateCompiler
    from lib.model_routing.domain import ProviderOfferingRef
    from lib.tasks_pkg.compaction._summary_routing import _bucket_aa

    from lib.model_routing.health import existing_owner_health_registry
    from lib.model_routing.dispatch_adapter import candidate_key_stats_identity
    from lib.key_stats import is_key_refused_for_optional_work, key_admission_batch

    boundary = OwnerBoundary.create(owner, tenant)
    authority = ModelRoutingRepository().get(boundary)
    compiler = RouteCandidateCompiler(authority.document)
    # Learned credential outages are owner facts that remove cooled candidates
    # after ranking; parent witnesses stay health-blind (identity, not availability).
    health = existing_owner_health_registry(owner, tenant)

    if parent_route_identities:
        if any(identity.get('revision') != authority.revision for identity in parent_route_identities):
            result['reason'] = 'parent_route_changed'
            return result
        resource_parents = []
        for identity in parent_route_identities:
            selection = NativeModelSelection(model=None, provider_offering=ProviderOfferingRef(
                identity['providerId'], identity['offeringId']))
            witnessed = [candidate for candidate in compiler.compile(selection, policy=RoutePolicy(
                required_capabilities=frozenset({'text'})))
                if (issued_route_identity(candidate, boundary, authority.revision)
                    if 'owner_user_id' in identity else route_identity(candidate, authority.revision)) == identity]
            if len(witnessed) != 1:
                result['reason'] = 'parent_route_changed'
                return result
            resource_parents.append(witnessed[0].credential.get('kind') in _RESOURCE_KINDS)
        subscription_main = all(resource_parents)
    kept_indices = _rust_bridge.call('routing_aux_filter_profiles', {
        'profiles': profiles,
        'owner': owner,
        'tenant': str(tenant or ''),
        'authority_revision': authority.revision,
        'parent_offering_ids': list(parent_offering_ids or ()),
    })
    candidates = []
    for p_idx in kept_indices:
        profile = profiles[int(p_idx)]
        provenance = profile.get('provenance') or {}
        aa_evidence = _bucket_aa({'members': [(None, profile)]})
        aa = aa_evidence[0] if aa_evidence else None
        selection = NativeModelSelection(model=None, provider_offering=ProviderOfferingRef(
            profile['providerId'], provenance['offeringId']))
        compiled = compiler.compile(selection, policy=RoutePolicy(
            required_capabilities=frozenset({'text'}),
            required_context=input_tokens + output_tokens))
        for candidate in compiled:
            identity = route_identity(candidate, authority.revision)
            if (identity in excluded_route_identities
                    or candidate_credential_excluded(candidate, excluded_routes, owner=owner, tenant=tenant)):
                continue
            actual_capacity = candidate_capacity(candidate, input_tokens, capacity_output_tokens)
            if actual_capacity < output_tokens:
                continue
            resource = candidate.credential.get('kind') in _RESOURCE_KINDS
            proxy_cost = None
            paid_cost, paid_basis, max_cost = None, None, None
            if resource:
                from lib.pricing._tables import pricing_for_model
                reference = pricing_for_model(candidate.model['model_id'])
                proxy = _project_cost({'providerId': candidate.provider_id,
                                       'declaredPricing': {'currency': 'USD',
                                           'unit': 'per_million_tokens', **reference} if reference else None},
                                      input_tokens, output_tokens)
                proxy_cost = float(proxy[0]) if proxy else None
            else:
                declared_price = candidate.offering.get('actual_pricing')
                price = _project_route_cost(
                    declared_price, provider_id=candidate.provider_id,
                    model_id=candidate.model['model_id'],
                    input_tokens=input_tokens, output_tokens=output_tokens)
                maximum_price = _project_route_cost(
                    declared_price, provider_id=candidate.provider_id,
                    model_id=candidate.model['model_id'],
                    input_tokens=input_tokens, output_tokens=actual_capacity)
                if price is not None and maximum_price is not None:
                    paid_cost, paid_basis = float(price[0]), price[1]
                    max_cost = float(maximum_price[0])
            scored = _rust_bridge.call('routing_aux_score_candidate', {
                'profile': profile,
                'aa': float(aa) if aa is not None else None,
                'resource': bool(resource),
                'proxy_cost': proxy_cost,
                'paid_cost': paid_cost,
                'paid_basis': paid_basis,
                'maximum_cost': max_cost,
                'subscription_main': bool(subscription_main),
                'main_serves_summary': bool(main_serves_summary),
                'main_cost': float(main_cost) if main_cost is not None else None,
            })
            if not scored:
                continue
            rank_row = {
                'tier': scored['tier'],
                'economicRank': scored['economicRank'],
                'aaIsNone': scored['aaIsNone'],
                'negAa': scored['negAa'],
                'qualityRank': scored['qualityRank'],
                'providerId': candidate.provider_id,
                'offeringId': candidate.offering['offering_id'],
                'deploymentId': candidate.deployment['deployment_id'],
                'credentialId': candidate.credential['credential_id'],
            }
            candidates.append((rank_row, candidate, scored['cost'], scored['basis'],
                               scored['evidence'], identity, scored['maximumCost'],
                               actual_capacity))
    if not candidates:
        return _exhausted_auxiliary_supply(result, authority.revision, parent_route_identities)
    leader_idx = int(_rust_bridge.call('routing_aux_pick_best', {
        'rows': [row[0] for row in candidates],
    }))
    leader = candidates[leader_idx]
    with key_admission_batch():
        usable = [row for row in candidates
                  if (health is None or not health.candidate_state(row[1])[0])
                  and not is_key_refused_for_optional_work(
                      *candidate_key_stats_identity(row[1], boundary))]
    if leader not in usable:
        _, lead, lead_cost, _, _, lead_identity, _, lead_capacity = leader
        result['_requestRoute'] = {
            'requestOwned': True, 'modelId': lead.model['model_id'],
            'providerId': lead.provider_id, 'routeIdentity': lead_identity,
            'declaredPricing': lead.offering.get('actual_pricing') if lead_cost is not None else None,
            'capacityOutputTokens': lead_capacity}
    if not usable:
        return _exhausted_auxiliary_supply(result, authority.revision, parent_route_identities)
    best_usable_idx = int(_rust_bridge.call('routing_aux_pick_best', {
        'rows': [row[0] for row in usable],
    }))
    _, candidate, cost, basis, evidence, identity, maximum_cost, actual_capacity = usable[best_usable_idx]
    evidence['eligibleRoutes'] = len(usable)
    # Health can recover at the same revision; count finite authority supply
    # separately from the routes that are usable at this instant.
    result.update(_auxiliaryWitnessCount=len(candidates),
                  modelId=candidate.model['model_id'], providerId=candidate.provider_id,
                  requestOwned=True, routeIdentity=identity,
                  reason='authorized_auxiliary_resource_policy',
                  projectedCostUsd=cost, costBasis=basis, selectionBasis=evidence,
                  declaredPricing=candidate.offering.get('actual_pricing') if cost is not None else None,
                  maximumCostUsd=maximum_cost, inputTokens=input_tokens,
                  capacityOutputTokens=actual_capacity,
                  _parentRouteIdentities=parent_route_identities)
    return result


def _dispose_owned_auxiliary_group(group):
    """Join an incomplete release once, without hiding its first failure.

    ExitStack consumes even failed callbacks. The existing disposer explicitly
    leaves a failed group retryable; retain this exact group until its bounded
    cleanup completes. Observer-only failures after disposal never replay it.
    Cleanup is not model recovery and the original failure still prevents
    summary adoption or route requalification.
    """
    from lib.model_routing.dispatch_adapter import dispose_routed_slot_group

    # This group is already leaving its request lifecycle. A failed physical
    # detach cannot leave its OAuth resolver callable by an unrelated picker.
    # Only these owned slot objects are fenced; catalog/key health is untouched.
    for handle in group.handles:
        with handle.slot._lock:
            handle.slot.is_available = False
    try:
        dispose_routed_slot_group(group)
    except BaseException as first_error:
        if not group.disposed:
            try:
                dispose_routed_slot_group(group)
            except BaseException as cleanup_error:
                raise first_error from cleanup_error
        raise


def mint_auxiliary_route(route, *, owner, tenant, lifecycle):
    """Bind the discovery witness before resolving any credential plaintext.

    Selection alone consults learned owner health and key-stats. A credential
    cooled by a concurrent request after selection is still minted and tried
    (dispatch demotes, never strands it); a second health filter here turned
    that race into a route-changed failure instead of the plan's own typed
    outcome. A billing stop recorded after selection is refused by the strict
    dispatch admission before any upstream request.
    """
    from lib.model_routing import NativeModelSelection, RoutePolicy
    from lib.model_routing.domain import ProviderOfferingRef
    from lib.model_routing.dispatch_adapter import mint_routed_slot_group
    from lib.llm_dispatch.provider_pin import provider_pin
    identity = route['routeIdentity']
    from lib.model_routing import ModelRoutingRepository, OwnerBoundary
    group = mint_routed_slot_group(
        ModelRoutingRepository(), OwnerBoundary.create(owner, tenant),
        selection=NativeModelSelection(model=None, provider_offering=ProviderOfferingRef(
            identity['providerId'], identity['offeringId'])),
        policy=RoutePolicy(required_capabilities=frozenset({'text'}),
                           required_context=route['inputTokens'] + route['capacityOutputTokens']),
        max_candidates=1, expected_route_identity=identity)
    lifecycle.callback(_dispose_owned_auxiliary_group, group)
    if candidate_capacity(group.candidates[0], route['inputTokens'], route['capacityOutputTokens']) < route['capacityOutputTokens']:
        raise ValueError('planned route capacity changed')
    lifecycle.enter_context(provider_pin(group.pin_id))
    return group
