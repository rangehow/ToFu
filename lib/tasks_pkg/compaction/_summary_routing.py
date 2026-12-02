"""Secret-free auxiliary planning through existing owner routing authority.

Native candidates need compiler authorization and are privately minted only at
summary dispatch. Parent provider/family and optional AA/profile coverage never
restrict eligibility; resource/cost/AA proxies rank routes, never free cash cost.
Legacy API callers without native authority retain same-pin selection. Explicit
main/disable fallback prohibit auxiliary compiler work. No secrets, registrations,
network probes or main model mutations occur here. Dispatch owns complete output,
provider scope restoration, credential teardown and durable adoption.
"""
from __future__ import annotations

import math

from lib.identity import tenant_scope
from lib.log import get_logger
from lib.model_info.capability_taxonomy import CHAT_EXCLUDED_CAPS as _NON_CHAT
from lib.tasks_pkg.compaction import _rust_bridge

logger = get_logger(__name__)

_MAIN = 'main'
_AA_CHEAPEST = 'aa-cheapest'
_CHEAPEST_ALIAS = 'qualified-cheapest'


def _mapping(value):
    return value if isinstance(value, dict) else {}


def _number(value):
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    value = float(value)
    return value if math.isfinite(value) and value >= 0 else None


def _tokens(value):
    return value if isinstance(value, int) and not isinstance(value, bool) and value >= 0 else None


def _bucket_aa(bucket):
    """Lowest exact Intelligence Index across every reachable offering."""
    profiles = [profile for _, profile in bucket['members']]
    res = _rust_bridge.call('routing_bucket_aa', {'profiles': profiles})
    if not res:
        return None
    return float(res['score']), dict(res['scores'])


def _project_cost(profile, input_tokens, output_tokens):
    """Cold-cache upper estimate, using one tier for every token component."""
    from lib.pricing import get_pricing_data
    from lib.pricing._provider import normalize_pricing, _choose_context_tier

    raw = _mapping(profile.get('declaredPricing'))
    if not raw:
        return None
    try:
        resolved = normalize_pricing('', raw)
        selected = _choose_context_tier(resolved.get('contextTiers'), input_tokens)
        if selected:
            resolved.update(selected)
        resolved_input = float(resolved['input'])
        resolved_output = float(resolved['output'])
        resolved_currency = str(resolved.get('currency') or raw.get('currency') or '')
    except Exception:
        return None
    if not (math.isfinite(resolved_input) and math.isfinite(resolved_output)):
        return None
    snapshot = _mapping(get_pricing_data())
    res = _rust_bridge.call(
        'routing_project_cost',
        {
            'provider_id': str(profile.get('providerId') or ''),
            'raw': raw,
            'resolved_input': resolved_input,
            'resolved_output': resolved_output,
            'resolved_currency': resolved_currency,
            'selected_tier_id': selected.get('id') if selected else None,
            'input_tokens': int(input_tokens),
            'output_tokens': int(output_tokens),
            'usd_to_cny': snapshot.get('usdToCny'),
            'exchange_rate_source': snapshot.get('exchangeRateSource'),
        },
    )
    if not res:
        return None
    return float(res['cost']), dict(res['basis'])


def _project_route_cost(declared, *, provider_id, model_id, input_tokens, output_tokens):
    """Project a route at its request-name rate card, else at its model price.

    Owner decision 2026-11-02: an Offering without its own rate card is priced at
    the model's maintained price through the verified lookup that summary
    settlement and main-route economics share, so a quote matches the booked
    cost. Unknown stays None, never free.
    """
    if declared:
        return _project_cost({'providerId': provider_id, 'declaredPricing': declared},
                             input_tokens, output_tokens)
    from lib.pricing import get_pricing_data
    from lib.tasks_pkg.compaction._summary_cost import (
        _lookup_verified_pricing, _verified_rates)
    try:
        pricing = _lookup_verified_pricing(model_id, provider_id, prompt_tokens=input_tokens)
        rates = _verified_rates(pricing, usd_to_cny=get_pricing_data().get('usdToCny'))
    except ValueError:
        return None
    projected = _project_cost({'providerId': provider_id, 'declaredPricing': {
        'unit': 'per_million_tokens', 'currency': rates['currency'],
        **{key: rates[key] for key in ('input', 'output', 'cacheReadMul', 'cacheWriteMul')},
    }}, input_tokens, output_tokens)
    if projected is None:
        return None
    cost, basis = projected
    return cost, {**basis, 'source': rates['source'],
                  'tierId': (pricing.get('selectedTier') or {}).get('id')}


def _authorized_buckets(dispatcher, profiles, *, owner, tenant, pin, provider,
                        allow_mixed_scope=False):
    """Every slot reachable by the returned model+pin must pass the join."""
    with dispatcher._lock:
        slots = list(dispatcher._selection_scope(pin))
    route_keys = set()
    for slot in slots:
        execution_pin = str(getattr(slot, 'provider_id', '') or '')
        if pin and execution_pin != pin:
            continue
        model = str(getattr(slot, 'logical_model', '') or getattr(slot, 'model', '') or '')
        route_keys.add((execution_pin, model))
    groups = []
    for key in sorted(route_keys):
        matcher = dispatcher._prefer_matcher(key[1])
        if not callable(matcher):
            continue
        members = [
            {
                'slotIdx': idx,
                'actualProvider': str(getattr(slot, 'routing_provider_id', '') or slot.provider_id),
                'offeringId': getattr(slot, 'route_offering_id', ''),
                'capabilities': list(getattr(slot, 'capabilities', ()) or ()),
                'requestScoped': bool(getattr(slot, 'request_scoped', False)),
                'ownerUserId': getattr(slot, 'routing_owner_user_id', 0),
                'billing': str(getattr(slot, 'oauth', '') or 'token_api'),
            }
            for idx, slot in enumerate(slots)
            if slot.provider_id == key[0] and matcher(slot)
        ]
        if members:
            groups.append({'pin': key[0], 'model': key[1], 'members': members})
    joined = _rust_bridge.call('routing_join_buckets', {
        'profiles': profiles, 'groups': groups, 'owner': owner, 'tenant': tenant,
        'pin': str(pin or ''), 'provider': str(provider or ''),
        'allow_mixed_scope': bool(allow_mixed_scope), 'excluded_caps': list(_NON_CHAT),
    })
    result = {}
    for entry in joined:
        key = (entry['key'][0], entry['key'][1])
        bucket = {
            'members': [(slots[int(s)], profiles[int(p)]) for s, p in entry['pairs']],
            'scope': tuple(entry['scope']),
        }
        if entry.get('nativeOnly'):
            bucket['nativeOnly'] = True
        result[key] = bucket
    return result


def _fits(bucket, input_tokens, output_tokens):
    from lib.llm_dispatch.context_policy import slot_context_window
    members = []
    for slot, profile in bucket['members']:
        declared_slot_window = _tokens(getattr(slot, 'context_window', None))
        members.append({
            'window': _tokens(profile.get('contextWindow')),
            'slotWindow': _tokens(slot_context_window(slot)) if declared_slot_window else None,
            'outputLimit': _tokens(getattr(slot, 'max_output_tokens', None)),
        })
    return bool(_rust_bridge.call('routing_fits_bucket', {
        'members': members, 'input_tokens': int(input_tokens), 'output_tokens': int(output_tokens),
    }))


def _qualify_exhausted_main(route, main, pin, input_tokens, target, allowance, exclusions):
    """Attach a parent dispatch allowance only to a fresh exhaustion witness."""
    supply = route.get('_exhaustedAuxiliarySupply')
    if not exclusions or not supply or not pin or route['providerId'] != pin:
        return route
    from lib.llm_dispatch.context_policy import slot_context_window
    from lib.model_info import _clamp_route_max_tokens, _route_output_limit_key

    revision, _ = supply
    for slot, profile in main['members']:
        # Profiles describe live authority, not the revision of an already
        # minted Python slot. Never use new profiles to refresh its grant.
        issued = getattr(slot, 'route_witness', None)
        if issued is not None and issued.get('revision') != revision:
            return route
        window = min(slot_context_window(slot), _tokens(profile.get('contextWindow')) or 0)
        route_key = _route_output_limit_key(
            provider_id=profile['providerId'], offering_id=slot.route_offering_id,
            deployment_id=slot.route_deployment_id, protocol=slot.protocol or 'openai',
            model=slot.model)
        allowance = min(window - input_tokens, _clamp_route_max_tokens(
            route['modelId'], allowance, route_key=route_key,
            declared_limit=int(slot.max_output_tokens or 0), wire_model=slot.model))
        if allowance < target:
            return route
    return dict(route, _mainRecoveryOutputTokens=allowance)


def _bucket_prices(bucket, input_tokens, output_tokens):
    prices = [_project_route_cost(profile.get('declaredPricing'),
                                  provider_id=profile['providerId'], model_id=profile['modelId'],
                                  input_tokens=input_tokens, output_tokens=output_tokens)
              for _, profile in bucket['members']]
    return prices if prices and all(price is not None for price in prices) else []


def _parent_route_identities(bucket, *, issued_parent=None):
    """Keep the original issued group; profiles cannot replace its revision."""
    if issued_parent is not None:
        return tuple(dict(identity) for identity in issued_parent['_parentRouteIdentities'])
    members = []
    for slot, profile in bucket['members']:
        provenance = profile['provenance']
        members.append({
            'revision': provenance.get('revision'),
            'providerId': profile['providerId'],
            'providerAccessId': provenance.get('providerAccessId'),
            'offeringId': getattr(slot, 'route_offering_id', ''),
            'deploymentId': getattr(slot, 'route_deployment_id', ''),
            'connectionId': getattr(slot, 'route_connection_id', ''),
            'credentialId': getattr(slot, 'route_credential_id', ''),
        })
    return tuple(_rust_bridge.call('routing_parent_identities', {'members': members}))


def _select_with_absent_legacy_main(result, task, dispatcher, profiles, *, owner, tenant,
                                    pin, input_tokens, output_tokens, capacity_output_tokens,
                                    excluded_routes, excluded_route_identities, prepare_dispatch):
    """No strict main slot means no reachable price baseline, not a new grant."""
    config = _mapping(task.get('config'))
    model = result['modelId']
    restrictions = (task.get('provider_id'), config.get('providerId'), config.get('provider_id'))
    if len({value for value in restrictions if value and value != pin}) > 1:
        return dict(result, reason='conflicting_provider_pins')
    if config.get('model') and config['model'] != model:
        return result
    from lib.model_routing import OwnerBoundary, request_routing_repository
    if request_routing_repository(task, OwnerBoundary.create(owner, tenant)) is not None:
        # This path mints from the durable owner table, not an SDK run's
        # private authority. Equal owner/tenant alone cannot authorize it.
        return result
    scope = {'pin': pin, 'legacy_provider': result['providerId']}
    present = dispatcher.loaded_model_match(model, **scope)
    if present is None and prepare_dispatch:
        # Only a real, unquoted summary may trigger a configured-pool load.
        # Quote/preflight reads do not resolve configured credentials.
        dispatcher.initialize()
        present = dispatcher.loaded_model_match(model, **scope)
    if present is not False:  # Unknown or present-but-unqualified is not absent.
        return result
    from lib.tasks_pkg.compaction._auxiliary_route import select_auxiliary_route
    try:
        native = select_auxiliary_route(
            dict(result), profiles, owner=owner, tenant=tenant,
            input_tokens=input_tokens, output_tokens=output_tokens,
            capacity_output_tokens=capacity_output_tokens, subscription_main=False,
            excluded_routes=excluded_routes, excluded_route_identities=excluded_route_identities)
    except Exception as exc:
        logger.debug('[SummaryRoute] Legacy recovery authority unavailable: %s', type(exc).__name__)
        return result
    if dispatcher.loaded_model_match(model, **scope) is not False:
        # A blocking authority read may have overlapped a picker reload.
        return result
    if native.get('requestOwned'):
        return native
    if native.get('_requestRoute'):
        result['_requestRoute'] = native['_requestRoute']
    return result


def select_summary_route(task, input_tokens, output_tokens, *,
                         capacity_output_tokens=None, excluded_routes=(),
                         excluded_route_identities=(), prepare_dispatch=False):
    """Return route, projected cost and optional AA selection evidence.

    Legacy providerId is an execution pin. requestOwned routes carry stable
    billing providerId plus routeIdentity for a private group minted at dispatch.
    Unknown prices stay None. Disabled/invalid policy or incomplete evidence
    retains the main route; selection never widens transport failure fallback.
    output_tokens is the priced projection; capacity_output_tokens is the
    transport allowance, which must fit without inflating projected spend.
    """
    task = _mapping(task)
    config = _mapping(task.get('config'))
    capacity_output_tokens = (output_tokens if capacity_output_tokens is None
                              else capacity_output_tokens)
    try:
        from lib.llm_dispatch.provider_pin import get_pinned_provider
        pinned = get_pinned_provider()
    except Exception:
        pinned = None

    def _safe_tok_arg(v):
        if type(v) is int:
            return v if v.bit_length() <= 63 else '__invalid__'
        return v if isinstance(v, (bool, type(None), float, str)) else '__invalid__'

    init = _rust_bridge.call('routing_init_route', {
        'task': {
            k: task.get(k) for k in ('model', '_pinned_provider_id', 'provider_id', 'disableModelFallback')
            if isinstance(task.get(k), (str, bool, int, float, type(None)))
        },
        'config': {
            k: config.get(k) for k in ('model', 'preset', '_pinned_provider_id', 'providerId', 'provider_id', 'disableModelFallback')
            if isinstance(config.get(k), (str, bool, int, float, type(None)))
        } | ({'compaction': {'summaryPolicy': (
                _mapping(config.get('compaction'))['summaryPolicy']
                if isinstance(_mapping(config.get('compaction'))['summaryPolicy'], (str, bool, int, float, type(None)))
                else '__invalid__')}}
             if 'summaryPolicy' in _mapping(config.get('compaction'))
             else {}),
        'input_tokens': _safe_tok_arg(input_tokens),
        'output_tokens': _safe_tok_arg(output_tokens),
        'capacity_output_tokens': _safe_tok_arg(capacity_output_tokens),
        'pinned_provider': str(pinned) if pinned else None,
    })
    result = dict(init['result'])
    if init.get('earlyReturn'):
        return result
    policy = str(init['policy'])
    disabled = bool(init['disabled'])
    model = str(init['model'])
    pin = str(init['pin'])
    provider = str(init['provider'])
    try:
        from lib.tasks_pkg.manager import task_user_id
        # task_user_id may stamp a compatibility principal: never mutate the
        # parent's task during speculative compaction preflight.
        owner = task_user_id(dict(task))
        principal = _mapping(task.get('_principalContext'))
        tenant = principal.get('tenant_id', task.get('_tenant_id'))
        if (task.get('_tenant_id') is not None
                and tenant_scope(task['_tenant_id']) != tenant_scope(tenant)):
            result['reason'] = 'conflicting_tenant_identity'
            return result
        from lib.llm_dispatch.native_context_scope import native_compaction_route_evidence
        issued_parent = native_compaction_route_evidence(task)
        if issued_parent is False:
            result['reason'] = 'native_parent_route_unready'
            return result
        from lib.llm_dispatch import get_dispatcher
        from lib.model_profiles import configured_model_profiles
        profiles = configured_model_profiles(owner_user_id=owner, tenant_id=tenant)
        dispatcher = get_dispatcher()
        buckets = _authorized_buckets(
            dispatcher, profiles, owner=owner, tenant=tenant, pin=pin, provider=provider)
        main_keys = sorted(key for key in buckets if key[1] == model)
        if len(main_keys) != 1 and not disabled and policy != _MAIN:
            expanded = _authorized_buckets(
                dispatcher, profiles, owner=owner, tenant=tenant,
                pin=pin, provider=provider, allow_mixed_scope=True)
            expanded_keys = sorted(key for key in expanded if key[1] == model)
            if len(expanded_keys) == 1 and _parent_route_identities(
                    expanded[expanded_keys[0]], issued_parent=issued_parent):
                buckets, main_keys = expanded, expanded_keys
        if len(main_keys) != 1:
            result['reason'] = 'main_route_unresolved'
            if policy == _AA_CHEAPEST and issued_parent is None:
                return _select_with_absent_legacy_main(
                    result, task, dispatcher, profiles, owner=owner, tenant=tenant, pin=pin,
                    input_tokens=input_tokens, output_tokens=output_tokens,
                    capacity_output_tokens=capacity_output_tokens, excluded_routes=excluded_routes,
                    excluded_route_identities=excluded_route_identities,
                    prepare_dispatch=prepare_dispatch)
            return result
        main_key = main_keys[0]
        main = buckets[main_key]
        result['providerId'] = main_key[0]
        parent_identities = _parent_route_identities(main, issued_parent=issued_parent)
        if issued_parent is not None:
            result.update(routeIdentity=dict(issued_parent['routeIdentity']),
                          _parentRouteIdentities=parent_identities)
            # Own profile/price reads remain available even for explicit main.
            # They cannot refresh stale issuance, nor authorize auxiliary work.
            if any(profile['provenance'].get('revision') != issued_parent['routeIdentity']['revision']
                   for _, profile in main['members']):
                result['reason'] = 'parent_route_changed'
                return result

        restrictions = (task.get('provider_id'), config.get('providerId'),
                        config.get('provider_id'))
        allowed_parent_providers = {main_key[0], *(profile['providerId']
                                                  for _, profile in main['members'])}
        if any(value and value not in allowed_parent_providers for value in restrictions):
            result['reason'] = 'conflicting_provider_pins'
            return result
        main_prices = _bucket_prices(main, input_tokens, output_tokens)
        main_cost = min(price[0] for price in main_prices) if main_prices else None
        main_serves_summary = (not main.get('nativeOnly')
                               and _fits(main, input_tokens, output_tokens))
        if main['scope'][2] != 'token_api':
            result.update(reason='subscription_route_preserved',
                          costBasis={'source': 'subscription_unpriced'})
            if disabled:
                result.update(policy=_MAIN, reason='disable_model_fallback')
                return result
            if policy == _MAIN:
                return result
            from lib.tasks_pkg.compaction._auxiliary_route import select_auxiliary_route
            try:
                native = select_auxiliary_route(
                    dict(result), profiles, owner=owner, tenant=tenant,
                    input_tokens=input_tokens, output_tokens=output_tokens,
                    capacity_output_tokens=capacity_output_tokens,
                    parent_offering_ids={profile['provenance']['offeringId']
                                         for _, profile in main['members']},

                    parent_route_identities=parent_identities,
                    main_cost=main_cost, main_serves_summary=main_serves_summary,
                    excluded_routes=excluded_routes, excluded_route_identities=excluded_route_identities)
                return _qualify_exhausted_main(native, main, pin, input_tokens, output_tokens,
                                                capacity_output_tokens, excluded_route_identities)
            except Exception as exc:
                logger.debug('[SummaryRoute] Auxiliary authority unavailable: %s',
                             type(exc).__name__)
                return result
        if main_prices:
            cost, basis = max(main_prices, key=lambda price: price[0])
            result.update(projectedCostUsd=cost, costBasis=basis)
        if disabled:
            result.update(policy=_MAIN, reason='disable_model_fallback')
            return result
        if policy == _MAIN:
            return result
        # Native owner authority expands supply beyond the parent group's pin.
        # A paid parent that can serve the summary is the paid baseline: only a
        # strictly cheaper paid route replaces it and owner resources are never
        # borrowed. Otherwise the cheapest known-price paid route leads.
        # Legacy/direct callers without that authority retain the AA API policy.
        try:
            from lib.tasks_pkg.compaction._auxiliary_route import select_auxiliary_route
            native = select_auxiliary_route(
                dict(result), profiles, owner=owner, tenant=tenant,
                input_tokens=input_tokens, output_tokens=output_tokens,
                capacity_output_tokens=capacity_output_tokens,
                subscription_main=False,

                parent_route_identities=parent_identities,
                parent_offering_ids={profile['provenance']['offeringId']
                                     for _, profile in main['members']},
                main_cost=main_cost, excluded_routes=excluded_routes,
                excluded_route_identities=excluded_route_identities,
                main_serves_summary=main_serves_summary)
            if native.get('requestOwned') or native.get('reason') == 'parent_route_changed':
                return native
            if excluded_route_identities and native.get('_exhaustedAuxiliarySupply'):
                return _qualify_exhausted_main(native, main, pin, input_tokens, output_tokens,
                                                capacity_output_tokens, excluded_route_identities)
            if native.get('_requestRoute'):
                result['_requestRoute'] = native['_requestRoute']
        except Exception as exc:
            logger.debug('[SummaryRoute] Native auxiliary authority unavailable: %s',
                         type(exc).__name__)
        if excluded_routes or excluded_route_identities:
            result['reason'] = 'no_remaining_authorized_auxiliary_route'
            return result
        if main.get('nativeOnly'):
            result['reason'] = 'main_route_unresolved'
            return result
        if not _fits(main, input_tokens, capacity_output_tokens):
            result['reason'] = 'main_capacity_unqualified'
            return result
        if not main_prices:
            result['reason'] = 'main_price_unknown'
            return result
        candidates = []
        for key, bucket in sorted(buckets.items()):
            if (key == main_key or key[0] != main_key[0]
                    or bucket['scope'] != main['scope']):
                continue
            aa = _bucket_aa(bucket)
            if aa is None:
                continue
            if not _fits(bucket, input_tokens, capacity_output_tokens):
                continue
            prices = _bucket_prices(bucket, input_tokens, output_tokens)
            if not prices:
                continue
            cost, basis = max(prices, key=lambda price: price[0])
            candidates.append({
                'cost': float(cost),
                'aaScore': float(aa[0]),
                'providerId': str(key[0]),
                'modelId': str(key[1]),
                'basis': basis,
                'aaScores': aa[1],
            })
        chosen = _rust_bridge.call('routing_rank_legacy', {
            'candidates': candidates,
            'main_cost': float(main_cost),
        })
        if not chosen:
            result['reason'] = 'no_eligible_cheaper_aa_route'
            return result
        result.update(chosen)
        return result
    except Exception as exc:
        # Supply/identity/pricing failures never turn into permission to use
        # ambient models. Leave main admission to the strict dispatch caller.
        logger.debug('[SummaryRoute] main route retained: %s', exc)
        result['reason'] = 'route_evidence_unavailable'
        return result


__all__ = ['select_summary_route']
