"""Final provider-prompt admission after every dynamic context injection.

The ordinary compaction pipeline runs before the round inbox is drained and
before the final tool surface is known.  This module is the last local safety
boundary before request-body construction: it measures messages plus tool
schemas, attempts one forced semantic summary, then refuses the dispatch when
required context still exceeds the ceiling. It never calls the main provider
with an oversized prompt or silently drops durable history.
"""

from __future__ import annotations

import os
from dataclasses import dataclass
from typing import Any, Literal

from lib.context_telemetry import validated_tool_schema_token_count
from lib.llm.llm_errors import (
    AbortedError, ContextCompactionError, LocalRequestPreparationError, PromptTooLongError,
)
from lib.log import audit_log, get_logger
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._admission_budget import (
    admission_ceiling_for_resolved_output, resolve_admission_budget,
)
from lib.tasks_pkg.compaction._layer2 import force_compact_if_needed
from lib.tasks_pkg.compaction._pipeline import recompose_context_after_compaction

from lib.tasks_pkg.context_composer.checklist import restore_checklist_context
from lib.tasks_pkg.context_composer.turn_requirements import refresh_turn_requirements
from lib.tasks_pkg.compaction._constants import (
    _COMPACTION_RESERVE, _OUTPUT_RESERVE, _PRESERVE_BUDGET_RATIO, _SUMMARY_TRIGGER_RATIO,
)
from lib.tasks_pkg.compaction._tokens import (
    _compaction_trigger_threshold, _count_tokens_authoritative,
    _pricing_tier_compaction_ceiling,
)
from lib.token_counter.base import (
    REUSABLE_TEXT_TOKEN_COUNTS_BY_IDENTITY_KEY,
)

logger = get_logger(__name__)

_MIN_SUMMARY_PRESERVE_TOKENS = 8_000
_MAX_SUMMARY_PRESERVE_TOKENS = 32_000
_MEASUREMENT_VERSION = 'tofu.prompt-admission/v2'

_PRICING_TIER_GUARD_ENV = 'TOFU_PRICING_TIER_DISPATCH_GUARD'
_PRICING_TIER_GUARD_OFF = frozenset({'0', 'false', 'off', 'no'})


def pricing_tier_dispatch_guard_enabled() -> bool:
    """Whether the final-admission pricing-tier guard is active.

    ``TOFU_PRICING_TIER_DISPATCH_GUARD=0`` is the rollback switch: it restores
    the previous behavior, where the provider pricing cliff is enforced only by
    the proactive per-round gate. Unset or any other value keeps the guard
    enabled. Read at call time so a running process can be rolled back without
    a restart; this is a kill switch, not a tunable target.
    """
    return ((os.environ.get(_PRICING_TIER_GUARD_ENV) or '').strip().lower()
            not in _PRICING_TIER_GUARD_OFF)


@dataclass(frozen=True, kw_only=True)
class PromptAdmissionPlanInput:
    """Frozen facts for one final candidate and its route, not execution config.

    ``total_tokens`` is the canonical full prompt count in serving units,
    including the candidate tool schemas. ``resolved_output_tokens`` must
    already be bound by the route or resolved for that very count (ordinary
    requested output caps do not qualify). The caller supplies matched facts;
    this carrier neither verifies provenance nor grants admission authority.
    """

    total_tokens: int | None = None
    context_window_tokens: int | None = None
    resolved_output_tokens: int | None = None


def plan_dispatch_prompt_limit(
    facts: PromptAdmissionPlanInput,
) -> Literal['fits', 'needs_compaction', 'unknown']:
    """Classify initial prompt pressure without resolving or applying anything."""
    def _safe_int(val):
        return val if type(val) is int and val.bit_length() <= 63 else None

    return _rust_bridge.call(
        'admission_plan_dispatch_limit',
        {
            'total_tokens': _safe_int(facts.total_tokens),
            'context_window_tokens': _safe_int(facts.context_window_tokens),
            'resolved_output_tokens': _safe_int(facts.resolved_output_tokens),
            'output_reserve': int(_OUTPUT_RESERVE),
            'compaction_reserve': int(_COMPACTION_RESERVE),
            'summary_trigger_ratio': float(_SUMMARY_TRIGGER_RATIO),
        },
    )


def _tool_schema_tokens(tools: Any, *, model: str) -> int:
    if not tools:
        return 0
    try:
        from lib.context_telemetry import tool_schema_tokens

        return max(0, int(tool_schema_tokens(tools, model=model) or 0))
    except Exception as exc:
        logger.debug('[PromptAdmission] tool-schema counter unavailable: %s', exc)
        try:
            import json

            from lib.token_counter.heuristic import cheap_estimate_text

            return max(0, int(cheap_estimate_text(json.dumps(
                tools, ensure_ascii=False, sort_keys=True,
                separators=(',', ':')))))
        except Exception as fallback_exc:
            logger.warning(
                '[PromptAdmission] tool-schema fallback failed: %s',
                fallback_exc,
            )
            return 0


def _resolved_ceiling(task: dict[str, Any], *, round_num: int,
                      input_tokens: int | None = None) -> tuple[int, int]:
    """Return ``(hard_ceiling, proactive_target)`` for this dispatch.

    Every round measures the full rendered prompt against the same
    route-derived safety ceiling. Retired economic targets, first dispatch
    and pricing-tier boundaries do not reduce physical model capacity.
    """
    return resolve_admission_budget(
        task, round_num=round_num, input_tokens=input_tokens)


def _measure(
    messages: list[dict[str, Any]],
    tools: Any,
    task: dict[str, Any],
    *,
    model: str,
    precomputed_tool_schema_tokens: Any = None,
) -> dict[str, Any]:
    detail: dict[str, Any] = {}
    prompt_tokens, method = _count_tokens_authoritative(
        messages,
        task,
        measurement_out=detail,
        tool_schema=tools,
        collect_reusable_text_counts=True,
    )
    schema_local = validated_tool_schema_token_count(
        tools, precomputed_tool_schema_tokens)
    if schema_local is None:
        schema_local = _tool_schema_tokens(tools, model=model)
    measurement = dict(_rust_bridge.call('admission_decompose', {
        'prompt_tokens': int(prompt_tokens),
        'local_total': int(detail.get('local_tokens') or 0),
        'schema_local': int(schema_local),
        'method': str(method or detail.get('method') or 'unknown'),
        'message_count': len(messages),
        'version': _MEASUREMENT_VERSION,
    }))
    if isinstance(detail.get('token_units'), dict):
        measurement['tokenUnits'] = detail['token_units']
    if detail.get('serving_measurement') is not None:
        measurement['_servingMeasurement'] = detail['serving_measurement']
    reusable_counts = detail.get(REUSABLE_TEXT_TOKEN_COUNTS_BY_IDENTITY_KEY)
    if isinstance(reusable_counts, dict):
        measurement[REUSABLE_TEXT_TOKEN_COUNTS_BY_IDENTITY_KEY] = reusable_counts
    return measurement


def sent_prompt_admission(admission: dict[str, Any], *, admitted_local_schema: Any,
                          sent_local_schema: int) -> dict[str, Any]:
    """The admission record restated for the tool schemas actually sent."""
    private_fields = {k: v for k, v in admission.items() if str(k).startswith('_')}
    public_fields = {k: v for k, v in admission.items() if not str(k).startswith('_')}
    restated = _rust_bridge.call(
        'admission_sent_prompt',
        {
            'admission': public_fields,
            'admitted_local_schema': admitted_local_schema if type(admitted_local_schema) is int else None,
            'sent_local_schema': int(sent_local_schema),
        },
    )
    restated.update(private_fields)
    return restated


def _record(
    task: dict[str, Any],
    *,
    round_num: int,
    stage: str,
    hard_ceiling: int,
    target: int,
    measurement: dict[str, Any],
    action: str,
    **extra: Any,
) -> None:
    public_measurement = {k: v for k, v in measurement.items() if not str(k).startswith('_')}
    evidence = dict(_rust_bridge.call('admission_build_evidence', {
        'budget_decision': task.get('_contextBudgetDecision') or None,
        'round_num': int(round_num),
        'stage': stage,
        'action': action,
        'hard_ceiling': int(hard_ceiling),
        'target': int(target),
        'measurement': public_measurement,
        'extra': dict(extra) if extra else None,
    }))
    history = task.setdefault('_promptAdmissionHistory', [])
    if isinstance(history, list):
        history.append(evidence)
        if len(history) > 8:
            del history[:-8]
    task['_lastPromptAdmission'] = evidence
    # The local count behind the serving-unit schema share; the round record
    # converts the sent schema count with this same ratio.
    task['_lastPromptAdmissionLocalSchemaTokens'] = measurement.get('_toolSchemaLocalTokens')
    try:
        audit_log(
            'provider_prompt_admission',
            conv=str(task.get('convId') or ''),
            task=str(task.get('id') or ''),
            **evidence,
        )
    except Exception as exc:
        logger.debug('[PromptAdmission] audit failed: %s', exc)


def _compact_pricing_tier_before_dispatch(
    messages: list[dict[str, Any]],
    task: dict[str, Any],
    *,
    round_num: int,
    measurement: dict[str, Any],
    pricing_target: int,
    measure,
) -> bool:
    """Run the ordinary semantic L2 because the final prompt crossed a tier.

    The proactive per-round gate runs before inbox, attachment and final tool
    surface injections, so only this final measurement sees the complete
    request. The compaction itself is the unchanged L2 path: same source plan,
    summary model, archive and receipt, with the same preservation ratio the
    proactive pricing-tier trigger uses. A failed attempt changes nothing; the
    caller keeps the physical admission ceiling and the next round retries.
    """
    preserve_budget = max(8_000, int(pricing_target * _PRESERVE_BUDGET_RATIO))
    reason = str(_rust_bridge.call('admission_format_reason', {
        'kind': 'pricing_tier',
        'total_tokens': int(measurement['totalTokens']),
        'message_tokens': int(measurement['messageTokens']),
        'schema_tokens': int(measurement['toolSchemaTokens']),
        'target': int(pricing_target),
        'window': None,
    }))
    compacted = force_compact_if_needed(
        messages,
        task=task,
        preserve_budget_tokens=preserve_budget,
        force=True,
        _compaction_trigger='pricing_tier',
        _compaction_reason=reason,
        _compaction_round=round_num,
        _measurement_out={
            'gate_tokens': int(measurement['totalTokens']),
            'message_tokens': int(measurement['messageTokens']),
            'message_count': int(measurement['messageCount']),
        },
        _dispatch_prompt_target=pricing_target,
        _dispatch_prompt_measure=measure,
        _result_meta={},
    )
    if compacted:
        recompose_context_after_compaction(messages, task=task)
        task['_lastCompactionRound'] = int(round_num)
    return bool(compacted)


def enforce_dispatch_prompt_limit(
    messages: list[dict[str, Any]],
    tools: Any,
    task: dict[str, Any],
    *,
    round_num: int,
    model: str,
    precomputed_tool_schema_tokens: Any = None,
) -> dict[str, Any]:
    """Bound the final prompt before request-body construction.

    Returns the final content-free measurement.  A summary model call is an
    internal compaction call whose own input is independently capped; this
    function controls the subsequent main agent call.
    """
    # Required execution state must be present even at round zero/Continue.
    # Optional per-round attachments run earlier and can be skipped or folded.
    refresh_turn_requirements(messages, task=task, model=model)
    restore_checklist_context(messages, task=task, model=model)
    before = _measure(
        messages,
        tools,
        task,
        model=model,
        precomputed_tool_schema_tokens=precomputed_tool_schema_tokens,
    )
    hard_ceiling, target = _resolved_ceiling(
        task, round_num=round_num, input_tokens=before['totalTokens'])
    pricing_target = (
        _pricing_tier_compaction_ceiling(task, model=model)
        if pricing_tier_dispatch_guard_enabled() else 0)
    pricing_action = ''
    if (0 < pricing_target < target
            and pricing_target < before['totalTokens'] <= target
            and task.get('_pricingTierDispatchGuardRound') != int(round_num)):
        task['_pricingTierDispatchGuardRound'] = int(round_num)
        _record(
            task,
            round_num=round_num,
            stage='initial',
            hard_ceiling=hard_ceiling,
            target=target,
            measurement=before,
            action='pricing_tier_compaction',
            pricingTargetTokens=pricing_target,
        )
        # Mirror the proactive tier trigger: deterministic pressure L1 first,
        # then the same semantic L2 only when the zero-LLM pass cannot reach
        # the boundary. Both paths preserve the physical admission ceiling.
        from lib.tasks_pkg.compaction._pressure import try_pressure_l1
        if try_pressure_l1(
                messages, task, target_tokens=pricing_target,
                total_tokens=before['totalTokens'],
                schema_tokens=int(before.get('toolSchemaTokens') or 0),
                mandatory=False, round_num=round_num,
                measure=lambda candidate: _measure(
                    candidate, tools, task, model=model,
                    precomputed_tool_schema_tokens=before.get(
                        '_toolSchemaLocalTokens'))['totalTokens']):
            pricing_action = 'pricing_tier_l1'
        elif _compact_pricing_tier_before_dispatch(
                messages, task, round_num=round_num, measurement=before,
                pricing_target=pricing_target,
                measure=lambda candidate: _measure(
                    candidate, tools, task, model=model,
                    precomputed_tool_schema_tokens=before.get(
                        '_toolSchemaLocalTokens'))['totalTokens']):
            pricing_action = 'pricing_tier_l2'
        else:
            pricing_action = 'pricing_tier_failed'
        if task.get('aborted'):
            from lib.tasks_pkg.compaction._summary_budget import cancel_summary_attempt
            cancel_summary_attempt(task)
            raise AbortedError(
                'Owner stopped prompt admission after pricing-tier compaction')
        refresh_turn_requirements(messages, task=task, model=model)
        restore_checklist_context(messages, task=task, model=model)
        before = _measure(
            messages, tools, task, model=model,
            precomputed_tool_schema_tokens=before.get(
                '_toolSchemaLocalTokens'))
        hard_ceiling, target = _resolved_ceiling(
            task, round_num=round_num, input_tokens=before['totalTokens'])
    if before['totalTokens'] <= target:
        action = 'admit'
        if pricing_action:
            action = ('pricing_tier_insufficient_admit'
                      if before['totalTokens'] > pricing_target
                      else f'{pricing_action}_admit')
        _record(
            task,
            round_num=round_num,
            stage='initial',
            hard_ceiling=hard_ceiling,
            target=target,
            measurement=before,
            action=action,
            **({'pricingTargetTokens': pricing_target} if pricing_action else {}),
        )
        return before

    message_target = target - int(before['toolSchemaTokens'])
    if message_target <= 0:
        _record(
            task,
            round_num=round_num,
            stage='initial',
            hard_ceiling=hard_ceiling,
            target=target,
            measurement=before,
            action='refuse_tool_surface',
        )
        raise PromptTooLongError(
            'Provider prompt refused before dispatch: the selected tool schemas '
            f'need {before["toolSchemaTokens"]:,} tokens, exceeding the '
            f'{hard_ceiling:,}-token prompt ceiling.',
            origin='local', reason='tool_schema_floor',
            tool_schema_tokens=before['toolSchemaTokens'],
            prompt_budget_tokens=hard_ceiling,
            total_tokens=before['totalTokens'],
            context_window_tokens=(task.get('_contextBudgetDecision') or {}).get(
                'contextWindowTokens'),
        )

    from lib.tasks_pkg.compaction._pressure import try_pressure_l1
    if try_pressure_l1(
            messages, task, target_tokens=target,
            total_tokens=before['totalTokens'],
            schema_tokens=before['toolSchemaTokens'], mandatory=True,
            round_num=round_num,
            measure=lambda candidate: _measure(
                candidate, tools, task, model=model,
                precomputed_tool_schema_tokens=before.get('_toolSchemaLocalTokens'))['totalTokens']):
        after_l1 = _measure(messages, tools, task, model=model,
                            precomputed_tool_schema_tokens=before.get('_toolSchemaLocalTokens'))
        hard_ceiling, target = _resolved_ceiling(
            task, round_num=round_num, input_tokens=after_l1['totalTokens'])

        before = after_l1
        if after_l1['totalTokens'] <= target:
            _record(task, round_num=round_num, stage='after_l1',
                    hard_ceiling=hard_ceiling, target=target,
                    measurement=after_l1, action='prune_then_admit')
            return after_l1

    from lib.tasks_pkg.compaction._pressure import retain_oversized_tool_batch
    if retain_oversized_tool_batch(
            messages, task, target_tokens=target,
            schema_tokens=before['toolSchemaTokens'],
            measure=lambda candidate: _measure(
                candidate, tools, task, model=model,
                precomputed_tool_schema_tokens=before.get('_toolSchemaLocalTokens'))['totalTokens']):
        after_retention = _measure(
            messages, tools, task, model=model,
            precomputed_tool_schema_tokens=before.get('_toolSchemaLocalTokens'))
        hard_ceiling, target = _resolved_ceiling(
            task, round_num=round_num, input_tokens=after_retention['totalTokens'])

        before = after_retention
        if after_retention['totalTokens'] <= target:
            _record(task, round_num=round_num, stage='after_tool_retention',
                    hard_ceiling=hard_ceiling, target=target,
                    measurement=after_retention, action='retain_tools_then_admit')
            return after_retention

    message_target = target - int(before['toolSchemaTokens'])
    _record(task, round_num=round_num, stage='before_summary',
            hard_ceiling=hard_ceiling, target=target, measurement=before,
            action='summary_required')
    preserve_budget = max(
        _MIN_SUMMARY_PRESERVE_TOKENS,
        min(_MAX_SUMMARY_PRESERVE_TOKENS, message_target // 4),
    )
    from lib.llm_dispatch.native_context_scope import native_compaction_route_ready
    if not native_compaction_route_ready(task):
        _record(task, round_num=round_num, stage='before_summary',
                hard_ceiling=hard_ceiling, target=target, measurement=before,
                action='refuse_summary_route')
        raise PromptTooLongError(
            'Native prompt requires an existing owned summary route; dispatch refused.',
            origin='local', reason='summary_route_unavailable',
            tool_schema_tokens=before['toolSchemaTokens'],
            prompt_budget_tokens=hard_ceiling,
            total_tokens=before['totalTokens'],
            context_window_tokens=(task.get('_contextBudgetDecision') or {}).get(
                'contextWindowTokens'),
        )
    compaction_meta: dict[str, Any] = {}
    window = (task.get('_contextBudgetDecision') or {}).get('contextWindowTokens')
    reason = str(_rust_bridge.call('admission_format_reason', {
        'kind': 'dispatch_guard',
        'total_tokens': int(before['totalTokens']),
        'message_tokens': int(before['messageTokens']),
        'schema_tokens': int(before['toolSchemaTokens']),
        'target': int(target),
        'window': window if type(window) is int and window > 0 else None,
    }))
    # A proven provider price boundary is tighter than the physical window;
    # plan the safety rewrite to land below it in the same summary pass.
    dispatch_target = (pricing_target
                       if 0 < pricing_target < target else target)
    compacted = force_compact_if_needed(
        messages,
        task=task,
        preserve_budget_tokens=preserve_budget,
        force=True,
        _compaction_trigger='dispatch_guard',
        _compaction_reason=reason,
        _compaction_round=round_num,
        _allow_deterministic_summary_fallback=True,
        # This is the final boundary: when the summary route is unavailable
        # (credential outage / no capable model), bound the context with the
        # same deterministic head-truncate the proactive path trusts instead
        # of surfacing a fatal ContextCompactionError.  Scoped to this pass —
        # proactive economic compaction keeps its summary-only discipline.
        _allow_head_truncate_fallback=True,
        _dispatch_prompt_target=dispatch_target,
        _dispatch_prompt_measure=lambda candidate: _measure(
            candidate, tools, task, model=model,
            precomputed_tool_schema_tokens=before.get('_toolSchemaLocalTokens'))['totalTokens'],
        _result_meta=compaction_meta,
    )
    if compacted:
        recompose_context_after_compaction(messages, task=task)
        task['_lastCompactionRound'] = int(round_num)

    # Inspect the actual resulting projection, not the compactor's boolean:
    # partial/fallback transformations may remove a carrier even on False.
    refresh_turn_requirements(messages, task=task, model=model)
    restore_checklist_context(messages, task=task, model=model)
    after_summary = _measure(
        messages,
        tools,
        task,
        model=model,
        precomputed_tool_schema_tokens=before.get('_toolSchemaLocalTokens'),
    )
    hard_ceiling, target = _resolved_ceiling(
        task, round_num=round_num, input_tokens=after_summary['totalTokens'])
    if task.get('aborted'):
        from lib.tasks_pkg.compaction._summary_budget import cancel_summary_attempt
        cancel_summary_attempt(task)
        raise AbortedError('Owner stopped prompt admission after summary settlement')
    if after_summary['totalTokens'] <= target:
        _record(
            task,
            round_num=round_num,
            stage='after_summary',
            hard_ceiling=hard_ceiling,
            target=target,
            measurement=after_summary,
            action='compact_then_admit',
        )
        return after_summary

    # A known local summarization/validation failure is not a provider context
    # overflow. Keep the typed distinction all the way to the error envelope so
    # operators investigate compaction code instead of asking users to switch
    # models or delete conversation history. Unknown/irreducible false returns
    # still use PromptTooLongError below.
    from lib.tasks_pkg.compaction._summary_budget import summary_failure_reason
    from lib.tasks_pkg.compaction._summary_failure import reconstructed_summary_failure
    credential_cause = reconstructed_summary_failure(
        task, summary_usage=compaction_meta.get('summary_usage'))
    local_failure = str(
        compaction_meta.get('summaryFailureReason')
        or summary_failure_reason(task)
        or compaction_meta.get('summaryRejectionReason')
        or ''
    ).strip()
    verdict = _rust_bridge.call('admission_post_summary_decision', {
        'compacted': bool(compacted),
        'local_failure': local_failure,
        'has_credential_cause': credential_cause is not None,
        'total_tokens': int(after_summary['totalTokens']),
        'message_tokens': int(after_summary['messageTokens']),
        'schema_tokens': int(after_summary['toolSchemaTokens']),
        'hard_ceiling': int(hard_ceiling),
        'decision': task.get('_contextBudgetDecision') or None,
    })
    outcome = verdict['outcome']
    if outcome == 'defer_physical_fit':
        logger.warning(
            '[Admission] summary failed (%s) but prompt (%d tokens) + '
            'max_tokens (%d) still fits the %d-token window — '
            'proceeding uncompacted; compaction retries next round',
            local_failure, after_summary['totalTokens'],
            int(verdict['roundMaxTokens']), int(verdict['contextLimit']))
        _record(
            task, round_num=round_num, stage='after_summary',
            hard_ceiling=hard_ceiling, target=target,
            measurement=after_summary, action=str(verdict['action']),
        )
        return after_summary
    _record(
        task, round_num=round_num, stage='after_summary',
        hard_ceiling=hard_ceiling, target=target,
        measurement=after_summary, action=str(verdict['action']),
    )
    if outcome == 'refuse_credentials':
        raise LocalRequestPreparationError(
            str(verdict['message']), stage='prompt_admission_summary',
        ) from credential_cause
    raise ContextCompactionError(
        str(verdict['message']), reason=str(verdict['reason']),
    )


__all__ = [
    'PromptAdmissionPlanInput',
    'enforce_dispatch_prompt_limit',
    'plan_dispatch_prompt_limit',
    'pricing_tier_dispatch_guard_enabled',
]
