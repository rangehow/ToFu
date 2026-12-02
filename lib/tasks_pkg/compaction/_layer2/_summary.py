"""Authorized query-aware L2 summary orchestration.

Entry point: _generate_query_aware_summary. This owner retains authority checks,
route selection, credential lifetime, budget settlement and usable-text recovery.
_summary_input prepares evidence; SummaryTransport records provider work, usage
and completion proof through the shared dispatch and stream-result boundaries.
"""

import hashlib
import json
import re

from contextlib import ExitStack

from lib.log import audit_log, get_logger

from lib.llm.stream_result import UnverifiedProviderStreamError
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._ownership import compaction_owner_key
from lib.tasks_pkg.compaction._summary_accounting import summary_model_admission
from lib.tasks_pkg.persistence_wait import settle_deferred_ready_events
from lib.tasks_pkg.compaction._layer2._summary_input import (
    SummaryInputPorts, build_summary_input, compose_summary_input,
    next_summary_pass, resolve_prior_receipt,
    _archived_prior_receipt as _archived_prior_receipt,
)
from lib.tasks_pkg.compaction._layer2._summary_transport import (
    IncompleteSummaryError, SummaryTransport,
)
from lib.tasks_pkg.compaction._constants import (
    _SUMMARY_MAX_TOKENS, _SUMMARY_DISPATCH_MAX_TOKENS,
)

#: Advisory receipt size (chars ≈ tokens × 4), never a text-slicing limit.
_SUMMARY_RECEIPT_MAX_CHARS = _SUMMARY_MAX_TOKENS * 4
from lib.tasks_pkg.compaction._layer2._prompt import (
    _SUMMARY_SYSTEM_PROMPT,
    _build_summary_user_content,
    summary_system_prompt,
    _ensure_summary_objective,
    _extract_latest_assistant_conclusions,
    _extract_prior_receipt,
    _format_messages_for_summary,
    _summary_input_char_budget,
    _summary_input_token_capacity,
)

logger = get_logger(__name__)



def _record_postprocess_degradation(
    *, conv_id: str, stage: str, exc: BaseException,
) -> None:
    """Emit content-free evidence that usable model output was recovered."""
    try:
        audit_log(
            'compaction_summary_postprocess_degraded',
            conv=str(conv_id or ''),
            stage=stage,
            error_type=type(exc).__name__,
        )
    except Exception as audit_exc:
        logger.debug(
            '[Summary] postprocess degradation audit failed: %s', audit_exc)


def _strip_analysis(content, *, tag: str, conv_id: str):
    """Drop ``<analysis>`` scratchpads; a sanitizer failure keeps the usable text."""
    if not isinstance(content, str):
        return content
    try:
        from lib.tasks_pkg.compaction import _rust_bridge

        return str(_rust_bridge.call('l2_strip_analysis', {'content': content}))
    except Exception as exc:
        logger.warning(
            '%s Summary post-processing degraded at analysis stripping '
            '(%s); retaining generated content', tag, type(exc).__name__)
        _record_postprocess_degradation(
            conv_id=conv_id, stage='analysis_strip', exc=exc)
        return content


def _summary_cache_affinity_id(conv_id: str, task: dict | None) -> str:
    """Return one opaque owner/conversation-scoped identity for L2 dispatch."""
    effective_conv_id = str(compaction_owner_key(task, conv_id)).strip()
    if not effective_conv_id:
        return ''

    owner_scope = 'unowned'
    if isinstance(task, dict) and task.get('_userId') is not None:
        try:
            from lib.tasks_pkg.manager import task_user_id
            owner_scope = str(task_user_id(task))
        except (TypeError, ValueError) as exc:
            logger.warning(
                '[Summary] refusing cache affinity for invalid task owner: %s',
                exc)
            return ''

    from lib.tasks_pkg.compaction import _rust_bridge

    return str(
        _rust_bridge.call(
            'l2_summary_cache_affinity',
            {'owner_scope': owner_scope, 'effective_conv_id': effective_conv_id},
        )
    )


def _codex_subscription_provider(task: dict | None) -> str:
    """Return the active Codex-subscription provider, if this task has one."""
    if not isinstance(task, dict):
        return ''
    try:
        from lib.llm_dispatch.provider_pin import get_pinned_provider
        pinned = get_pinned_provider() or ''
    except Exception as exc:
        logger.debug('[Summary] provider-pin lookup failed: %s', exc)
        pinned = ''
    cfg = task.get('config') or {}
    explicit = [pinned, task.get('provider_id') or '', cfg.get('providerId') or cfg.get('provider_id') or '']
    sticky_key = ''
    if not pinned and compaction_owner_key(task):
        try:
            from lib.llm_dispatch.conv_affinity import get_preferred_key
            sticky_key = str(get_preferred_key(compaction_owner_key(task)) or '')
        except Exception as exc:
            logger.debug('[Summary] sticky Codex-provider lookup failed: %s', exc)
    model_hint = str(task.get('model') or cfg.get('model') or cfg.get('preset') or '')
    slots_payload = []
    try:
        from lib.llm_dispatch import get_dispatcher
        dispatcher = get_dispatcher()
        dispatcher.initialize()
        slots_payload = [
            {
                'providerId': str(getattr(slot, 'provider_id', '') or ''),
                'oauth': str(getattr(slot, 'oauth', '') or ''),
                'affinityKey': str(slot.affinity_key()) if callable(getattr(slot, 'affinity_key', None)) else '',
                'model': str(getattr(slot, 'model', '') or ''),
                'logicalModel': str(getattr(slot, 'logical_model', '') or ''),
            }
            for slot in dispatcher.slots
        ]
    except Exception as exc:
        logger.debug('[Summary] Codex-provider slot lookup failed: %s', exc)
    return str(_rust_bridge.call('summary_codex_resolve_full', {
        'pinned': str(pinned), 'explicit_candidates': [str(c) for c in explicit],
        'sticky_key': sticky_key, 'model_hint': model_hint, 'slots': slots_payload,
    }))


def _summary_authority_evidence(task: dict | None) -> str:
    """Snapshot the owner, parent route and policy before any blocking discovery."""
    if not isinstance(task, dict):
        return ''
    view = dict(task)
    try:
        from lib.tasks_pkg.manager import task_user_id
        task_user_id(view)
    except (ValueError, TypeError, PermissionError):
        pass
    config = view.get('config') or {}
    from lib.llm_dispatch.native_context_scope import native_compaction_route_evidence
    return str(_rust_bridge.call('summary_authority_evidence', {
        'view': {k: view.get(k) for k in (
            '_userId', '_principalContext', '_tenant_id', 'model',
            '_pinned_provider_id', 'provider_id', 'disableModelFallback')},
        'config': {k: config.get(k) for k in (
            'model', 'preset', '_pinned_provider_id', 'providerId',
            'provider_id', 'disableModelFallback', 'compaction')},
        'native_evidence': native_compaction_route_evidence(view),
    }))


def _summary_input_ports(task: dict | None = None) -> SummaryInputPorts:
    """Bind input policy at call time; quote pricing and dispatch share it."""
    return SummaryInputPorts(
        input_char_budget=_summary_input_char_budget,
        prior_receipt=_extract_prior_receipt, archived_receipt=_archived_prior_receipt,
        latest_assistant=_extract_latest_assistant_conclusions,
        format_history=_format_messages_for_summary,
        user_content=_build_summary_user_content, system_prompt=summary_system_prompt(task),
    )


def _summary_request_input_tokens(
    messages: list, current_query: str, *, task: dict | None,
    source_messages: list | None, anchor_text: str,
    continuity_fold: frozenset = frozenset(),
) -> int:
    """Estimated input of the request _generate_query_aware_summary dispatches."""
    from lib.tasks_pkg.compaction._tokens import _estimate_total_tokens
    return _estimate_total_tokens(compose_summary_input(
        messages, current_query, task=task, source_messages=source_messages,
        anchor_text=anchor_text, ports=_summary_input_ports(task),
        continuity_fold=continuity_fold).prompt)


def _summary_route_matches_quote(summary_route: dict, expected_route: dict) -> bool:
    """Keep route identity, capacity and the authorized spending ceiling."""
    from lib.tasks_pkg.compaction import _rust_bridge

    return bool(
        _rust_bridge.call(
            'l2_summary_route_matches_quote',
            {'summary_route': summary_route, 'expected_route': expected_route},
        )
    )


_CANDIDATE_MINT_REFUSALS = frozenset({
    'credential_secret_missing', 'credential_secret_invalid',
    'model_route_endpoint_invalid',
})  # Stale issuance, owner mismatch and storage errors are not candidate-local.


def _main_summary_fallback_route(model, pin, policy, excluded_routes):
    """Recover only through the parent's already-issued, independent model route."""
    from lib.llm_dispatch import get_dispatcher
    main_slots = [slot for slot in get_dispatcher().slots.scope(pin)
                  if model in (slot.logical_model, slot.model)]
    return _rust_bridge.call('summary_main_fallback_route', {
        'model': str(model or ''),
        'pin': str(pin or ''),
        'policy': str(policy or ''),
        'main_slots_oauth': [str(getattr(slot, 'oauth', '') or '') for slot in main_slots],
        'excluded_resolvers': [str(ex.get('resolver') or '') for ex in excluded_routes],
    })


def _requalified_summary_plan(task, initial, *, input_tokens, allowance, exclusions, refused):
    from lib.tasks_pkg.compaction._summary_routing import select_summary_route

    plan = select_summary_route(
        task, input_tokens=input_tokens, output_tokens=_SUMMARY_MAX_TOKENS,
        capacity_output_tokens=allowance, excluded_routes=exclusions,
        excluded_route_identities=refused)
    ok = _rust_bridge.call('summary_requalify_check', {
        'initial': {
            'policy': initial.get('policy'),
            'routeIdentity': initial.get('routeIdentity'),
            '_parentRouteIdentities': list(initial.get('_parentRouteIdentities') or ()),
        },
        'plan': {
            'policy': plan.get('policy'),
            'requestOwned': plan.get('requestOwned'),
            'routeIdentity': plan.get('routeIdentity'),
            '_parentRouteIdentities': list(plan.get('_parentRouteIdentities') or ()),
            '_exhaustedAuxiliarySupply': (
                [plan['_exhaustedAuxiliarySupply'][0], list(plan['_exhaustedAuxiliarySupply'][1])]
                if plan.get('_exhaustedAuxiliarySupply') else None
            ),
        },
    })
    return plan if ok else None


def _summary_request_key(
    messages: list, *, owner_user_id: int | None, summary_route: dict,
    model: str | None, pinned_provider: str | None, codex_provider: str, config: dict,
    expected_route: dict | None = None, output_tokens: int | None = None,
) -> str:
    """Digest evidence, full issued authority and the current spending constraints."""
    def _route_view(r):
        if not isinstance(r, dict):
            return None
        out = {k: r.get(k) for k in (
            'modelId', 'providerId', 'policy', 'requestOwned', 'projectedCostUsd',
            'routeIdentity', 'declaredPricing', 'capacityOutputTokens',
        ) if k in r}
        if '_parentRouteIdentities' in r:
            p = r['_parentRouteIdentities']
            out['_parentRouteIdentities'] = list(p) if isinstance(p, tuple) else p
        if '_requestRoute' in r:
            out['_requestRoute'] = _route_view(r['_requestRoute'])
        return out

    return str(_rust_bridge.call('summary_build_request_key', {
        'messages': messages,
        'owner_user_id': owner_user_id,
        'summary_route': _route_view(summary_route),
        'model': model,
        'pinned_provider': pinned_provider,
        'codex_provider': str(codex_provider or ''),
        'compaction_cfg': config.get('compaction') or {},
        'expected_route': _route_view(expected_route),
        'output_tokens': output_tokens,
    }))


def _generate_rolling_summary(messages: list, current_query: str, log_prefix: str,
                              *, conv_id: str, task: dict | None, on_delta,
                              usage_out: dict | None, anchor_text: str,
                              source_messages: list | None,
                              output_budget_tokens: int | None,
                              input_tokens: int,
                              continuity_fold: frozenset = frozenset()) -> str | None:
    """Summarize evidence larger than the summarizer window in rolling passes."""
    from lib.tasks_pkg.compaction._tokens import _estimate_total_tokens
    capacity_tokens = _summary_input_token_capacity(task)
    tag = f'{log_prefix}[Summary]' if log_prefix else '[Summary]'
    logger.info('%s Summary input %d tokens exceeds the summarizer window capacity '
                '%d; summarizing in rolling window-sized passes',
                tag, input_tokens, capacity_tokens)
    ports = _summary_input_ports(task)
    receipt = resolve_prior_receipt(
        messages, task=task, source_messages=source_messages, ports=ports)[0]
    remaining = list(messages)
    call_rows = []
    passes = 0
    while remaining:
        planned = next_summary_pass(
            remaining, current_query, task=task, source_messages=source_messages,
            anchor_text=anchor_text, ports=ports, prior_receipt=receipt,
            capacity_tokens=capacity_tokens, estimate=_estimate_total_tokens,
            continuity_fold=continuity_fold)
        if planned is None:
            logger.warning('%s Required summary evidence exceeds the summarizer window '
                           'even one part at a time; keeping source intact', tag)
            return None
        pass_messages, remaining = planned
        passes += 1
        logger.info('%s Rolling summary pass %d: %d messages, %d remaining',
                    tag, passes, len(pass_messages), len(remaining))
        if isinstance(usage_out, dict):
            usage_out.pop('_summaryCalls', None)
        receipt = _generate_query_aware_summary(
            pass_messages, current_query, log_prefix, conv_id=conv_id, task=task,
            on_delta=None if remaining else on_delta, usage_out=usage_out,
            anchor_text=anchor_text, source_messages=source_messages,
            output_budget_tokens=output_budget_tokens, prior_receipt=receipt,
            planned_pass=True, continuity_fold=continuity_fold)
        if isinstance(usage_out, dict):
            call_rows.extend(usage_out.get('_summaryCalls') or ())
            if call_rows:
                usage_out['_summaryCalls'] = list(call_rows)
        if receipt is None:
            return None
    return receipt


def _generate_query_aware_summary(messages: list, current_query: str,
                                   log_prefix: str = '',
                                   conv_id: str = '',
                                   task: dict | None = None,
                                   on_delta=None,
                                   usage_out: dict | None = None,
                                   anchor_text: str = '',
                                   source_messages: list | None = None,
                                   expected_route: dict | None = None,
                                   output_budget_tokens: int | None = None,
                                   prior_receipt: str | None = None, planned_pass: bool = False,
                                   continuity_fold: frozenset = frozenset()) -> str | None:
    """Generate a complete query-aware summary on an authorized route."""
    settle_deferred_ready_events(task)  # ready receipts precede every paid request
    authority_evidence = _summary_authority_evidence(task)
    model_admission = summary_model_admission(task)
    from lib.llm_dispatch import dispatch_chat, dispatch_stream
    from lib.llm.llm_errors import AbortedError, LocalRequestPreparationError
    dispatch_output_tokens = int(_rust_bridge.call('summary_dispatch_output_budget', {
        'output_budget_tokens': (
            output_budget_tokens
            if isinstance(output_budget_tokens, (int, bool, float, str, type(None)))
            else '__invalid__'
        ),
        'default_max': int(_SUMMARY_DISPATCH_MAX_TOKENS),
    }))

    original_output_allowance = dispatch_output_tokens
    conv_id = compaction_owner_key(task, conv_id)
    tag = f'{log_prefix}[Summary]' if log_prefix else '[Summary]'

    # Stop-priority wire: a summary running inside a LIVE task turn shares
    # the turn's abort signal. Without it the cheap-model call (seconds to a
    # minute on a near-full window) invisible-walls a user Stop until it
    # completes — the "pause stuck behind compaction" report. Only live
    # runtime task dicts (which always carry the 'aborted' key —
    # handle_abort_at_round_start indexes it directly) get the wire;
    # synthetic dicts (manual /compact, standalone callers) keep the
    # historical unabortable behavior.
    abort_check = None
    if isinstance(task, dict) and 'aborted' in task:
        from lib.agent_loop.agent_loop import AbortSignal
        abort_check = AbortSignal.from_task_flag(task).is_set
        if abort_check():
            logger.info('%s Summary skipped — task aborted before dispatch',
                        tag)
            return None

    from lib.tasks_pkg.compaction._summary_budget import (
        SummaryBudget, bounded_summary_task)
    _summary_messages = build_summary_input(
        messages, current_query, task=task, source_messages=source_messages,
        anchor_text=anchor_text, log_prefix=tag, ports=_summary_input_ports(task),
        prior_receipt=prior_receipt, continuity_fold=continuity_fold)
    from lib.tasks_pkg.compaction._tokens import _estimate_total_tokens
    composed_input_tokens = _estimate_total_tokens(_summary_messages)
    if not (planned_pass or expected_route is not None
            or composed_input_tokens <= _summary_input_token_capacity(task)):
        return _generate_rolling_summary(
            messages, current_query, log_prefix, conv_id=conv_id, task=task,
            on_delta=on_delta, usage_out=usage_out, anchor_text=anchor_text,
            source_messages=source_messages, output_budget_tokens=output_budget_tokens,
            input_tokens=composed_input_tokens, continuity_fold=continuity_fold)

    codex_provider = _codex_subscription_provider(task)
    summary_affinity_id = _summary_cache_affinity_id(conv_id, task)
    from lib.tasks_pkg.manager import task_user_id
    owner_user_id = task_user_id(task) if isinstance(task, dict) else None

    from lib.llm_dispatch.native_context_scope import native_compaction_route_ready
    if isinstance(task, dict) and not native_compaction_route_ready(task):
        logger.info('%s Native summary route unavailable; preserving source', tag)
        return None

    budget = None
    summary_route = {}
    summary_input_tokens = 0
    summary_attempts = []
    failure_evidence = None
    dispatch_options = {'thinking_enabled': False}
    if isinstance(task, dict):
        from lib.llm_dispatch.provider_pin import get_pinned_provider
        cfg = task.get('config') or {}
        model = task.get('model') or cfg.get('model') or cfg.get('preset')

        from lib.tasks_pkg.compaction._summary_routing import select_summary_route
        summary_input_tokens = composed_input_tokens
        summary_route = select_summary_route(
            task, input_tokens=summary_input_tokens,
            output_tokens=_SUMMARY_MAX_TOKENS,
            capacity_output_tokens=dispatch_output_tokens, prepare_dispatch=expected_route is None)
        model = summary_route.get('modelId') or model

        if summary_route.get('requestOwned'):
            dispatch_output_tokens = min(dispatch_output_tokens, summary_route['capacityOutputTokens'])
        if isinstance(usage_out, dict):
            usage_out['_summaryRoute'] = summary_route
        request_key = None
        if bounded_summary_task(task):
            request_key = _summary_request_key(
                _summary_messages, owner_user_id=owner_user_id, summary_route=summary_route,
                model=model, pinned_provider=get_pinned_provider(),
                codex_provider=codex_provider, config=cfg,
                expected_route=expected_route, output_tokens=dispatch_output_tokens,
            )
        if bounded_summary_task(task) or 'aborted' in task:
            budget = SummaryBudget(task, abort_check, request_key=request_key)
            abort_check = budget.is_set
            if abort_check() or not model:
                budget.finish(False)
                budget.project_usage(usage_out)
                return None
        if _summary_authority_evidence(task) != authority_evidence:
            if budget is not None:
                budget.finish(False, failure_reason='summary_route_revalidation_failed')
                budget.project_usage(usage_out)
            logger.info('%s Summary authority changed during initial selection; '
                        'preserving source without dispatch', tag)
            return None
        if expected_route is not None:
            # Revalidate the exact request, but never buy a different route or
            # exceed the quote authorizing this optional cache rewrite.
            if not _summary_route_matches_quote(summary_route, expected_route):
                if budget is not None:
                    budget.finish(
                        False, failure_reason='summary_route_revalidation_failed')
                    budget.project_usage(usage_out)
                logger.info('%s Summary route/quote changed since preflight; '
                            'preserving source without dispatch', tag)
                return None
        if summary_route.get('reason') in {
                'conflicting_provider_pins', 'conflicting_tenant_identity',
                'native_parent_route_unready', 'parent_route_changed'}:
            if budget is not None:
                budget.finish(False, failure_reason='summary_route_revalidation_failed')
                budget.project_usage(usage_out)
            logger.warning('%s Summary route identity conflict (%s); keeping source intact',
                           tag, summary_route['reason'])
            return None
        if model:
            # Keep waitable upstream failures inside the common dispatcher.
            # A summary-only 429 ceiling turns temporary TPM/gateway pressure
            # into a failed compaction before the authorized route can recover.
            dispatch_options = dict(prefer_model=model, strict_model=True,
                                    thinking_enabled=False)

    if model_admission is not None:
        dispatch_options['model_budget_admit'] = model_admission

    transport = SummaryTransport(
        messages=_summary_messages, conv_id=conv_id, affinity_id=summary_affinity_id,
        owner_user_id=owner_user_id, log_prefix=tag, abort_check=abort_check,
        on_delta=on_delta, usage_out=usage_out,
        dispatch_chat=dispatch_chat, dispatch_stream=dispatch_stream,
    )

    def _dispatch(capability: str):
        return transport.dispatch(
            capability, summary_route=summary_route, codex_provider=codex_provider,
            auxiliary_pin=auxiliary_pin, dispatch_output_tokens=dispatch_output_tokens,
            dispatch_options=dispatch_options,
        )

    from lib.tasks_pkg.compaction._summary_failure import (
        MAX_SUMMARY_ATTEMPTS, validate_summary_failure)
    from lib.llm.llm_errors import SubscriptionCredentialUnavailableError, SubscriptionLoginRequiredError
    from lib.llm_dispatch._api_errors import DispatchNoCapableSlot
    from lib.model_routing.domain import ModelRoutingError
    from lib.tasks_pkg.compaction._auxiliary_route import (
        credential_route_exclusion, group_credential_excluded,
        mint_auxiliary_route, record_auxiliary_route_success)

    # Main identity is fixed before any auxiliary group pins its own provider.
    main_model = ((task.get('model') or (task.get('config') or {}).get('model')
                   or (task.get('config') or {}).get('preset'))
                  if isinstance(task, dict) else None)
    # Active thread pin, else the task's own route group (as in selection).
    main_pin = ((get_pinned_provider() or str(task.get('_pinned_provider_id')
                 or (task.get('config') or {}).get('_pinned_provider_id') or ''))
                if isinstance(task, dict) else '')
    main_codex_provider = codex_provider  # Streaming-only subscription mains keep streaming.
    auxiliary_lifecycle = ExitStack()
    auxiliary_pin = ''
    dispatch_succeeded = False
    failure_reason = 'summary_dispatch_failed'
    initial_route = summary_route
    excluded_routes = []
    excluded_route_identities = []
    principal = (task.get('_principalContext') or {}) if isinstance(task, dict) else {}
    tenant = principal.get('tenant_id', task.get('_tenant_id')) if isinstance(task, dict) else None

    # Local refusals only consume the initial finite witness supply.
    eligible_checks = initial_route.get('_auxiliaryWitnessCount', 1)
    checked_groups = 0
    cleanup_failed = False
    primary_error_active = False  # This invocation is propagating, not its caller.

    def _close_route():
        nonlocal auxiliary_lifecycle, auxiliary_pin, cleanup_failed
        nonlocal failure_evidence, failure_reason
        closing = auxiliary_lifecycle
        auxiliary_lifecycle = ExitStack()
        auxiliary_pin = ''
        try:
            closing.close()
        except BaseException:
            cleanup_failed = True
            failure_evidence = None
            failure_reason = 'summary_dispatch_failed'
            raise

    main_fallback_used = False

    def _may_requalify():
        return (expected_route is None and initial_route.get('requestOwned')
                and initial_route.get('policy') == 'aa-cheapest'
                and len(summary_attempts) < MAX_SUMMARY_ATTEMPTS
                and not (transport.observed_provider_work or transport.transport_completed)
                and not (abort_check and abort_check())
                and _summary_authority_evidence(task) == authority_evidence)

    def _use_route(route, allowance):
        nonlocal summary_route, model, dispatch_options, dispatch_output_tokens
        summary_route, model, dispatch_output_tokens = route, route['modelId'], allowance
        dispatch_options = {**dispatch_options, 'prefer_model': model, 'strict_model': True}
        if isinstance(usage_out, dict):
            usage_out['_summaryRoute'] = summary_route
        return True

    def _fall_back_to_main_route(qualified=None):
        nonlocal main_fallback_used, codex_provider
        if main_fallback_used or not main_model or not main_pin or not _may_requalify():
            return False
        candidate = _main_summary_fallback_route(main_model, main_pin, initial_route['policy'], excluded_routes)
        if not candidate:
            return False
        allowance = original_output_allowance
        if qualified is not None:
            allowance = qualified.get('_mainRecoveryOutputTokens')
            if not allowance or (qualified['modelId'], qualified['providerId']) != (main_model, main_pin):
                return False
            candidate.update(reason='main_after_auxiliary_route_refusal', capacityOutputTokens=allowance)
        main_fallback_used, codex_provider = True, main_codex_provider
        return _use_route(candidate, allowance)

    def _reselect_route(*, allow_qualified_main=False):
        if not _may_requalify() or (checked_groups >= eligible_checks and not allow_qualified_main):
            return False
        candidate = _requalified_summary_plan(
            task, initial_route, input_tokens=summary_input_tokens, allowance=original_output_allowance,
            exclusions=excluded_routes, refused=excluded_route_identities)
        if not candidate or not _may_requalify():  # Discovery may have blocked on authority reads.
            return False
        if not candidate.get('requestOwned'):
            return allow_qualified_main and _fall_back_to_main_route(qualified=candidate)
        if checked_groups >= eligible_checks:
            return False
        return _use_route(candidate, min(original_output_allowance, candidate['capacityOutputTokens']))

    def _requalify_unavailable_group(reason):
        # Exclude this exact witness. No provider dispatch or retry took place.
        excluded_route_identities.append(summary_route['routeIdentity'])
        _close_route()
        logger.info('%s Summary candidate refused before send: model=%s provider=%s reason=%s',
                    tag, model, summary_route['providerId'], reason)
        return _reselect_route(allow_qualified_main=True)

    try:
        while True:
            if abort_check and abort_check():
                return None
            if _summary_authority_evidence(task) != authority_evidence:
                failure_evidence = None
                failure_reason = 'summary_route_revalidation_failed'
                return None
            group = None
            if summary_route.get('requestOwned'):
                checked_groups += 1
                try:
                    group = mint_auxiliary_route(summary_route, owner=owner_user_id,
                                                  tenant=tenant, lifecycle=auxiliary_lifecycle)
                except ModelRoutingError as error:
                    if error.kind in _CANDIDATE_MINT_REFUSALS and _requalify_unavailable_group(error.kind):
                        continue
                    raise
                auxiliary_pin = group.pin_id
                # Transport selection follows the materialized credential,
                # never a provider brand or the parent OAuth slot.
                codex_provider = group.pin_id if group.primary.slot.oauth == 'codex' else ''
                if group_credential_excluded(group, excluded_routes, owner=owner_user_id, tenant=tenant):
                    excluded_routes.append(credential_route_exclusion(
                        group, owner=owner_user_id, tenant=tenant))
                    _close_route()
                    if _reselect_route() or _fall_back_to_main_route():
                        continue
                    return None
            # A new qualified transport is not proof that the previous
            # credential outage remains the overall outcome. Only its own
            # proven unsent failure may publish that cause again.
            failure_evidence = None
            failure_reason = 'summary_dispatch_failed'
            if _summary_authority_evidence(task) != authority_evidence:
                failure_reason = 'summary_route_revalidation_failed'
                return None  # Secret materialization can wait too; cleanup stays owned.
            try:
                content, usage = _dispatch('text' if dispatch_options.get('strict_model') else 'cheap')
            except DispatchNoCapableSlot:
                if transport.observed_provider_work or transport.transport_completed:
                    raise RuntimeError('summary route exhausted after provider work')
                if group is not None and _requalify_unavailable_group('no_capable_slot'):
                    continue
                raise
            except LocalRequestPreparationError as error:
                cause = error.__cause__
                unsent = (not error.provider_reached and not transport.observed_provider_work
                          and not transport.transport_completed)
                # Sign-in expiry is not availability evidence and retrying the
                # same login cannot satisfy it, but an independently qualified
                # credential can still serve this unchanged, unsent request.
                sign_in_required = unsent and isinstance(cause, SubscriptionLoginRequiredError)
                safe = None
                if unsent and isinstance(cause, SubscriptionCredentialUnavailableError):
                    safe = validate_summary_failure({
                        'code': 'summary_credentials_unavailable',
                        'authIssue': cause.reason, 'credentialSource': cause.credential_source,
                        'providerReached': False})
                if safe is None and not sign_in_required:
                    failure_evidence = None
                    raise
                failure_evidence = safe
                attempt = {
                    'modelId': summary_route.get('modelId') or model,
                    'providerId': summary_route.get('providerId') or '',
                    'status': 'failed', 'providerReached': False}
                if safe is not None:
                    failure_reason = 'summary_credentials_unavailable'
                    attempt.update(authIssue=safe['authIssue'],
                                   credentialSource=safe['credentialSource'])
                summary_attempts.append(attempt)
                if group is not None:
                    # Dispatch already taught owner route health once (sign-in
                    # included), so later summaries skip a cooling credential;
                    # this exclusion keeps the rest of this summary off it.
                    excluded_routes.append(credential_route_exclusion(
                        group, owner=owner_user_id, tenant=tenant))
                    _close_route()
                reroutable = sign_in_required or cause.transient
                if reroutable and _reselect_route():
                    logger.info('%s Requalified independent summary credential route', tag)
                    continue
                if reroutable and _fall_back_to_main_route():
                    logger.info('%s Summary credential unavailable; using authorized main route', tag)
                    continue
                if sign_in_required:
                    failure_reason = 'summary_permission_denied'
                    failure_evidence = {'code': failure_reason}
                    logger.warning('%s Summary route requires subscription sign-in and no '
                                   'independent route qualified (will keep messages intact)', tag)
                return None
            except AbortedError:
                raise
            except (IncompleteSummaryError, UnverifiedProviderStreamError):
                raise  # Observed work never buys an unqualified second summary.
            except Exception as error:
                if (transport.transport_completed or budget is not None
                        or dispatch_options.get('strict_model')):
                    raise
                logger.warning('%s cheap-tier summary dispatch failed (%s) — '
                               'retrying on any text-capable slot', tag, type(error).__name__)
                content, usage = _dispatch('text')
            if group is not None:
                record_auxiliary_route_success(group, owner=owner_user_id, tenant=tenant)
            if summary_route.get('requestOwned') or main_fallback_used:
                summary_attempts.append({
                    'modelId': summary_route['modelId'], 'providerId': summary_route['providerId'],
                    'status': 'succeeded', 'providerReached': True})
            failure_evidence = None
            failure_reason = 'summary_dispatch_failed'
            break

        # Reject scratchpad-only output before objective injection can make it
        # appear useful.
        content = _strip_analysis(content, tag=tag, conv_id=conv_id)
        dispatch_succeeded = isinstance(content, str) and bool(content.strip())
        if not dispatch_succeeded:
            failure_reason = 'summary_empty'
            failure_evidence = {'code': failure_reason}
        if budget is not None and budget.is_set():
            dispatch_succeeded = False
            return None  # User cancellation wins a race with completion.
    except AbortedError:
        failure_evidence = None
        failure_reason = 'summary_cancelled'
        dispatch_succeeded = False
        logger.info('%s Summary cancelled; messages kept intact', tag)
        return None
    except Exception as e:
        if cleanup_failed:
            primary_error_active = True
            raise  # Teardown failure is not credential recovery authority.
        from lib.tasks_pkg.compaction._summary_failure import classify_summary_failure
        failure_evidence = classify_summary_failure(
            e, provider_completed=transport.transport_completed)
        failure_reason = failure_evidence['code']
        logger.warning('%s Summary dispatch failed (will keep messages intact): %s '
                       'code=%s model=%s route_reason=%s', tag, type(e).__name__,
                       failure_reason, summary_route.get('modelId') or '?', summary_route.get('reason') or '?')
        return None
    except BaseException:
        primary_error_active = True
        # Cancellation/fatal exits need not be reflected in task.aborted.
        # Never settle an earlier unsent cause over unknown or observed work.
        failure_evidence = None
        failure_reason = 'summary_dispatch_failed'
        dispatch_succeeded = False
        raise

    finally:
        try:
            auxiliary_lifecycle.close()
        except BaseException as cleanup_error:
            # Cleanup is part of adoption. It cannot publish a succeeded budget
            # or leave a credential cause masking an internal teardown defect.
            dispatch_succeeded = False
            failure_evidence = {'code': 'summary_dispatch_failed'}
            failure_reason = 'summary_dispatch_failed'
            logger.warning('%s Auxiliary route teardown failed: %s',
                           tag, type(cleanup_error).__name__)
            if not primary_error_active:
                raise
        finally:
            if budget is not None:
                budget.finish(dispatch_succeeded, failure_reason=failure_reason,
                              failure_evidence=failure_evidence, attempts=summary_attempts)
                budget.project_usage(usage_out)
            elif isinstance(usage_out, dict):
                if summary_attempts:
                    usage_out['_summaryAttempts'] = list(summary_attempts)
                if failure_evidence is not None:
                    usage_out['_summaryFailure'] = failure_evidence

    return _shaped_summary_text(content, usage, tag=tag, conv_id=conv_id,
                                anchor_text=anchor_text)


def _shaped_summary_text(content, usage, *, tag: str, conv_id: str,
                         anchor_text: str) -> str | None:
    """Shape one complete provider result into the receipt text, or ``None``."""
    if not isinstance(content, str) or not content.strip():
        logger.warning('%s Summary model returned empty or non-text content', tag)
        return None

    usage = usage if isinstance(usage, dict) else {}
    in_tok = usage.get('prompt_tokens', 0)
    out_tok = usage.get('completion_tokens', 0)

    # Dispatch and receipt shaping are separate fault domains. Once a complete
    # provider result exists, a local sanitizer/objective bug must never turn
    # it into ``None`` and force the original oversized prompt back through
    # admission. Each stage keeps the last usable text on failure.
    processed = content
    try:
        shaped = _ensure_summary_objective(
            processed,
            anchor_text=anchor_text,
        )
        if not isinstance(shaped, str):
            raise TypeError('objective injection returned non-text content')
        processed = shaped
    except Exception as exc:
        logger.warning(
            '%s Summary post-processing degraded at objective injection '
            '(%s); retaining generated content', tag, type(exc).__name__)
        _record_postprocess_degradation(
            conv_id=conv_id, stage='objective_injection', exc=exc)

    processed = processed.strip()
    if not processed:
        logger.warning('%s Summary became empty after post-processing', tag)
        return None
    # The prompt target is advisory. Its tail may contain a binding instruction
    # or unfinished action, so never slice completed output. Candidate adoption
    # separately checks savings, required state and final prompt admission.
    if len(processed) > _SUMMARY_RECEIPT_MAX_CHARS:
        logger.info('%s Complete summary exceeds advisory target (%d chars); '
                    'preserving tail for candidate validation', tag, len(processed))
    logger.info('%s Summary generated: %d chars  in=%d  out=%d tokens',
                tag, len(processed), in_tok, out_tok)
    return processed
