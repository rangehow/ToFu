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
from lib.tasks_pkg.compaction._admission_budget import (
    admission_ceiling_for_resolved_output, resolve_admission_budget,
)
from lib.tasks_pkg.compaction._layer2 import force_compact_if_needed
from lib.tasks_pkg.compaction._pipeline import recompose_context_after_compaction

from lib.tasks_pkg.context_composer.checklist import restore_checklist_context
from lib.tasks_pkg.context_composer.turn_requirements import refresh_turn_requirements
from lib.tasks_pkg.compaction._constants import _PRESERVE_BUDGET_RATIO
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
    """Classify initial prompt pressure without resolving or applying anything.

    Over-budget does not promise compaction is possible. A fit applies only
    to the supplied candidate, not a later injection or provider dispatch.
    """
    total = facts.total_tokens
    window = facts.context_window_tokens
    output = facts.resolved_output_tokens
    if (type(total) is not int or not 0 < total <= 2**53 - 1
            or type(window) is not int or not 0 < window <= 2**53 - 1
            or type(output) is not int or not 0 < output < window):
        return 'unknown'

    _, window_safety, _ = _compaction_trigger_threshold(context_limit=window)
    ceiling = admission_ceiling_for_resolved_output(
        window=window, window_safety=window_safety, output=output)
    return 'fits' if total <= ceiling else 'needs_compaction'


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
    # The canonical counter above counts the complete request, including the
    # selected tool surface.  Schema counting is only a decomposition for
    # diagnostics and the message compaction budget; adding it again would
    # trigger lossy compaction one whole tool catalog too early.
    prompt_tokens = max(0, int(prompt_tokens))
    # The total is in the serving model's units; the schema count is local.
    # Decompose the total by the schema's local share so message and schema
    # budgets add up to the number compared with the ceiling.
    local_total = int(detail.get('local_tokens') or 0)
    schema_tokens = (min(prompt_tokens, -(-prompt_tokens * schema_local // local_total))
                     if local_total > 0 else schema_local)
    message_tokens = max(0, prompt_tokens - schema_tokens)
    measurement = {
        'measurementVersion': _MEASUREMENT_VERSION,
        'messageTokens': message_tokens,
        'toolSchemaTokens': schema_tokens,
        'totalTokens': prompt_tokens,
        'method': str(method or detail.get('method') or 'unknown'),
        'messageCount': len(messages),
        # Reused as the next count's local schema evidence (and telemetry).
        '_toolSchemaLocalTokens': schema_local,
    }
    if isinstance(detail.get('token_units'), dict):
        measurement['tokenUnits'] = detail['token_units']
    if detail.get('serving_measurement') is not None:
        # Rides only to the body built from this admission (round request
        # builder); it carries the request ledger and is never evidence.
        measurement['_servingMeasurement'] = detail['serving_measurement']
    reusable_counts = detail.get(
        REUSABLE_TEXT_TOKEN_COUNTS_BY_IDENTITY_KEY)
    if isinstance(reusable_counts, dict):
        measurement[REUSABLE_TEXT_TOKEN_COUNTS_BY_IDENTITY_KEY] = (
            reusable_counts)
    return measurement


def sent_prompt_admission(admission: dict[str, Any], *, admitted_local_schema: Any,
                          sent_local_schema: int) -> dict[str, Any]:
    """The admission record restated for the tool schemas actually sent.

    Admission measures the candidate surface before a route is chosen and
    stays that upper bound; a route's tool-name budget can then hide tools.
    The schema share is converted to serving units at the admission's own
    serving/local ratio, the total stays messages plus schemas, and the
    measured pre-route values remain as ``admitted*``.
    """
    serving_schema = int(admission.get('toolSchemaTokens') or 0)
    local_schema = admitted_local_schema if type(admitted_local_schema) is int else 0
    sent_serving = (-(-sent_local_schema * serving_schema // local_schema)
                    if local_schema > 0 else sent_local_schema)
    restated = dict(admission)
    restated['admittedToolSchemaTokens'] = serving_schema
    restated['admittedTotalTokens'] = int(admission.get('totalTokens') or 0)
    restated['toolSchemaTokens'] = sent_serving
    restated['totalTokens'] = int(admission.get('messageTokens') or 0) + sent_serving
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
    # Object identities authorize reuse only during the immediately following
    # body build. They are never task/audit evidence, even though their counts
    # contain no prompt text.
    public_measurement = {
        key: value
        for key, value in measurement.items()
        if not str(key).startswith('_')
    }
    evidence = {
        **(task.get('_contextBudgetDecision') or {}),
        'round': int(round_num) + 1,
        'stage': stage,
        'action': action,
        'hardCeilingTokens': int(hard_ceiling),
        'targetTokens': int(target),
        **public_measurement,
        **extra,
    }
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
    preserve_budget = max(
        8_000, int(pricing_target * _PRESERVE_BUDGET_RATIO))
    reason = (
        f'final rendered prompt {measurement["totalTokens"]:,} tokens exceeds '
        f'{pricing_target:,}-token provider pricing tier '
        f'(messages {measurement["messageTokens"]:,} + tool schemas '
        f'{measurement["toolSchemaTokens"]:,}); compacting before dispatch')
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
    reason = (
        f'final rendered prompt {before["totalTokens"]:,} tokens exceeds '
        f'{target:,}-token admission target '
        f'(messages {before["messageTokens"]:,} + tool schemas {before["toolSchemaTokens"]:,})')
    window = (task.get('_contextBudgetDecision') or {}).get('contextWindowTokens')
    if type(window) is int and window > 0:
        reason += (f'; route window {window:,}, '
                   f'output/safety headroom {max(0, window - target):,}')
    reason += ('; local pre-dispatch safeguard. Row totals estimate the full '
               'request; the archived snapshot counts messages only.')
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
    if not compacted and local_failure:
        # A failed summary is not automatically fatal: when the uncompacted
        # prompt still PHYSICALLY fits the model window (prompt + this
        # round's max_tokens), proceed this round and let the per-round
        # pipeline retry compaction on the next one. Endpoint-load transport
        # errors on the summary call are transient — killing the task with
        # tens of thousands of tokens of window headroom left (TB2.1 v10: 6
        # trials died at 128K of a 200K window on a summary transport_error)
        # forfeits otherwise-healthy work for a retryable failure. The fatal
        # path below stays for prompts that genuinely cannot fit.
        decision = task.get('_contextBudgetDecision') or {}
        _context_limit = decision.get('contextWindowTokens', 0)
        _round_max_tokens = decision.get('resolvedOutputTokens', 0)
        _safety = decision.get('windowSafetyTokens', 0)
        _fits = (
            type(_context_limit) is int and _context_limit > 0
            and type(_round_max_tokens) is int and _round_max_tokens > 0
            and type(_safety) is int
            and after_summary['totalTokens'] <= min(hard_ceiling, _safety)
            and after_summary['totalTokens'] + _round_max_tokens <= _context_limit
        )
        if _fits:
            logger.warning(
                '[Admission] summary failed (%s) but prompt (%d tokens) + '
                'max_tokens (%d) still fits the %d-token window — '
                'proceeding uncompacted; compaction retries next round',
                local_failure, after_summary['totalTokens'],
                _round_max_tokens, _context_limit)
            _record(
                task,
                round_num=round_num,
                stage='after_summary',
                hard_ceiling=hard_ceiling,
                target=target,
                measurement=after_summary,
                action='defer_compaction_physical_fit',
            )
            return after_summary
        if credential_cause is not None and local_failure == 'summary_credentials_unavailable':
            _record(
                task,
                round_num=round_num,
                stage='after_summary',
                hard_ceiling=hard_ceiling,
                target=target,
                measurement=after_summary,
                action='refuse_summary_credentials',
            )
            # Reuse the existing typed vocabulary and envelope recovery action.
            # Only issued current evidence reconstructs the direct cause; no
            # prompt, source reference or original exception message is retained.
            raise LocalRequestPreparationError(
                'Local prompt admission refused: summary credentials are '
                'unavailable and required context remains over the prompt '
                'ceiling. No main-provider request was sent.',
                stage='prompt_admission_summary',
            ) from credential_cause
        _record(
            task,
            round_num=round_num,
            stage='after_summary',
            hard_ceiling=hard_ceiling,
            target=target,
            measurement=after_summary,
            action='refuse_compaction_error',
        )
        raise ContextCompactionError(
            'Automatic context compaction failed locally before provider '
            f'dispatch ({local_failure}); the prompt remains '
            f'{after_summary["totalTokens"]:,} tokens. No main-provider '
            'request was sent.',
            reason=local_failure,
        )

    # A generation-level economic guard must not silently destroy durable
    # history when the semantic summary failed.  Deterministic head truncation
    # remains reserved for the separate reactive correctness path after a real
    # provider/window rejection.
    _record(
        task,
        round_num=round_num,
        stage='after_summary',
        hard_ceiling=hard_ceiling,
        target=target,
        measurement=after_summary,
        action='refuse_summary_failed',
    )
    raise ContextCompactionError(
        'Local prompt admission refused before dispatch: bounded semantic compaction '
        'did not reduce required context below the local admission ceiling '
        f'({after_summary["totalTokens"]:,} > {hard_ceiling:,} tokens; '
        f'messages {after_summary["messageTokens"]:,}, tools '
        f'{after_summary["toolSchemaTokens"]:,}). No main-provider request was sent.',
        reason='insufficient_reduction',
    )


__all__ = [
    'PromptAdmissionPlanInput',
    'enforce_dispatch_prompt_limit',
    'plan_dispatch_prompt_limit',
    'pricing_tier_dispatch_guard_enabled',
]
