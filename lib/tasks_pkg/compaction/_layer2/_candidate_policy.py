"""L2 candidate eligibility and cache economics before/after summary I/O (Rust-backed)."""
from __future__ import annotations

from dataclasses import dataclass
from typing import Callable

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._constants import (
    _AUTO_COMPACT_MIN_REDUCTION_RATIO, _SUMMARY_MAX_TOKENS,
    _SUMMARY_DISPATCH_MAX_TOKENS,
)
from lib.tasks_pkg.compaction._layer2._source_plan import CompactionSources
from lib.tasks_pkg.compaction._layer2._projection import (
    _retained_projection, _with_restoration_reserve,
)

logger = get_logger('lib.tasks_pkg.compaction._layer2._compact')


@dataclass(frozen=True, slots=True)
class EconomicPolicyPorts:
    """Bind current estimate, accounting and retry policies once per attempt."""
    estimate_tokens: Callable
    projected_summary_usage: Callable
    payback_policy: Callable
    defer_retry: Callable
    cache_economics: Callable
    summary_usage_tokens: Callable


@dataclass(frozen=True, slots=True)
class EconomicPreflight:
    active: bool
    payback_limit: float
    payback_policy: dict
    projected_summary_cost: int
    summary_route: dict | None


@dataclass(frozen=True, slots=True)
class CandidateEconomics:
    summary_cost_tokens: int
    accounting: dict | None
    adoption: dict | None


def _json_safe_econ(econ: dict | None) -> dict:
    if not isinstance(econ, dict):
        return {}
    out = {}
    for k, v in econ.items():
        if isinstance(v, float) and v != v:
            out[k] = None
        elif isinstance(v, float) and (v == float('inf') or v == float('-inf')):
            out[k] = None
        else:
            out[k] = v
    return out


def _restore_inf_payback(econ: dict) -> dict:
    if econ.get('payback_rounds') is None:
        econ['payback_rounds'] = float('inf')
    return econ


def proactive_economic_attempt(options: dict, *, tokens_before: int, usable: int) -> bool:
    """Safety is mandatory even when this entry came from the economic pipeline."""
    return bool(_rust_bridge.call('policy_proactive_attempt', {
        'proactive_flag': bool(options.get('_proactive_economic')),
        'tokens_before': int(tokens_before),
        'usable': int(usable),
    }))


def defers_for_unverified_pricing(
    task: dict | None, options: dict, *, tokens_before: int, usable: int,
    pricing_verified: Callable,
) -> bool:
    """Whether an optional attempt must defer whatever source or route it plans."""
    return (proactive_economic_attempt(options, tokens_before=tokens_before, usable=usable)
            and not pricing_verified(task, prompt_tokens=tokens_before))


def admit_compaction_sources(
    messages: list, task: dict | None, sources: CompactionSources, *,
    options: dict, tokens_before: int, usable: int, current_query: str,
    anchor_text: str, result_meta: dict, log_prefix: str, ports: EconomicPolicyPorts,
    unverified_pricing_deferral: bool = False,
) -> EconomicPreflight | str:
    """Decline empty/uneconomic source before buying a summary."""
    _proactive = proactive_economic_attempt(
        options, tokens_before=tokens_before, usable=usable)
    _payback_limit, _payback_policy = ports.payback_policy(
        task,
        current_round=options.get('_compaction_round'),
        remaining_api_rounds=options.get('_compaction_remaining_api_rounds'),
    )

    if not any(m.get('role') != 'system' for m in sources.summary_input):
        from lib.tasks_pkg.compaction._summary_budget import bounded_summary_task as _bst_gate
        if (options.get('_compaction_trigger') == 'dispatch_guard'
                and options.get('_allow_head_truncate_fallback')
                and not _bst_gate(task)):
            logger.info('%s [Compact] dispatch_guard: nothing foldable — '
                        'deferring to the over-window deterministic head '
                        'truncate (context must be bounded)', log_prefix)
            return ''
        logger.info('%s [Compact] Nothing foldable — no old region and preserved '
                    'turn has <= hot-tail tool rounds; skipping', log_prefix)
        if isinstance(result_meta, dict):
            result_meta.update({'compacted': False, 'reason': 'nothing_foldable'})
        if _proactive:
            ports.defer_retry(task, tokens_before, reason='nothing_foldable')
        return ('Context compaction skipped — no foldable history '
                '(preserved turn within the hot-round tail). '
                'Messages preserved as-is.')

    if not _proactive:
        return EconomicPreflight(False, _payback_limit, _payback_policy, 0, None)

    _foldable_tokens = ports.estimate_tokens(sources.summary_input)
    _projected_summary_cost = ports.projected_summary_usage(
        sources.summary_input, current_query, task,
        anchor_text=anchor_text, source_messages=messages,
        **({'continuity_fold': sources.continuity_fold} if sources.continuity_fold else {}))
    retained = _retained_projection(
        sources.old_messages, sources.recent_messages, sources.anchor_msg,
        sources.retained_entries, task=task)
    if sources.continuity_handoff is not None:
        from lib.tasks_pkg.compaction._handoff import insert_compaction_handoff
        insert_compaction_handoff(retained, sources.continuity_handoff)
    _best_candidate_tokens = ports.estimate_tokens(
        _with_restoration_reserve(retained, messages, task=task))
    _restored_context_reserve = max(0, _best_candidate_tokens - ports.estimate_tokens(retained))
    if unverified_pricing_deferral:
        _projected_route = {'reason': 'main_route_pricing_unverified'}
    else:
        from lib.tasks_pkg.compaction._summary_routing import select_summary_route
        _projected_route = select_summary_route(
            task or {}, input_tokens=max(0, _projected_summary_cost - _SUMMARY_MAX_TOKENS),
            output_tokens=_SUMMARY_MAX_TOKENS,
            capacity_output_tokens=(sources.summary_output_budget or _SUMMARY_DISPATCH_MAX_TOKENS))
    _best_econ = ports.cache_economics(
        task, tokens_before=tokens_before,
        candidate_tokens=_best_candidate_tokens,
        summary_usage_tokens=_projected_summary_cost,
        summary_cost={'costUsd': _projected_route.get('projectedCostUsd')})
    verdict = _rust_bridge.call('policy_evaluate_preflight', {
        'tokens_before': int(tokens_before),
        'foldable_tokens': int(_foldable_tokens),
        'best_econ': _json_safe_econ(_best_econ),
        'payback_limit': float(_payback_limit),
        'payback_policy': _payback_policy,
        'restored_reserve': int(_restored_context_reserve),
        'projected_summary_cost': int(_projected_summary_cost),
        'projected_route': {'reason': _projected_route.get('reason', 'unknown')},
        'unverified_pricing_deferral': bool(unverified_pricing_deferral),
        'min_reduction_ratio': float(_AUTO_COMPACT_MIN_REDUCTION_RATIO),
    })
    econ = _restore_inf_payback(dict(verdict['economics']))
    if not verdict['admitted']:
        reason = str(verdict['reason'])
        if isinstance(result_meta, dict):
            rm = dict(verdict['resultMeta'])
            if 'economics' in rm:
                rm['economics'] = econ
            result_meta.update(rm)
        if reason == 'low_yield':
            logger.info(
                '%s [Compact] Proactive low-yield decline before summary: '
                'foldable=%d total=%d projected_reduction=%.1f%% < %.1f%%',
                log_prefix, _foldable_tokens, tokens_before,
                float(verdict['bestReduction']) * 100,
                _AUTO_COMPACT_MIN_REDUCTION_RATIO * 100)
        else:
            logger.info(
                '%s [Compact] Proactive uneconomic decline before summary: '
                'foldable=%d total=%d cache_read=%d projected_rewrite=%d '
                'summary_estimate=%d payback=%.2f rounds > %.2f '
                'pricing_known=%s summary_cost_known=%s route_reason=%s '
                '— deferring optional summary',
                log_prefix, _foldable_tokens, tokens_before,
                econ['cache_read_tokens'], econ['cache_rewrite_tokens'],
                _projected_summary_cost, econ['payback_rounds'], _payback_limit,
                econ.get('pricing_known'), econ.get('summary_cost_known'),
                verdict.get('routeReason', 'unknown'))
        ports.defer_retry(task, tokens_before, reason=reason, economics=econ)
        return str(verdict['message'])

    return EconomicPreflight(
        active=True, payback_limit=_payback_limit,
        payback_policy=_payback_policy,
        projected_summary_cost=_projected_summary_cost,
        summary_route=_projected_route,
    )


def admit_compaction_candidate(
    messages: list, new_messages: list, task: dict | None,
    policy: EconomicPreflight, *, candidate_tokens: int, tokens_before: int,
    summary_usage: dict, result_meta: dict, log_prefix: str, ports: EconomicPolicyPorts,
) -> CandidateEconomics | str:
    """Charge paid summary work separately from the future adoption decision."""
    if not policy.active:
        return CandidateEconomics(ports.summary_usage_tokens(summary_usage), None, None)

    _restored_context_reserve = max(0, ports.estimate_tokens(
        _with_restoration_reserve(new_messages, messages, task=task)) - candidate_tokens)
    _economic_candidate_tokens = candidate_tokens + _restored_context_reserve
    _summary_cost_tokens = ports.summary_usage_tokens(summary_usage)
    _accounting_econ = ports.cache_economics(
        task, tokens_before=tokens_before,
        candidate_tokens=_economic_candidate_tokens,
        summary_usage_tokens=_summary_cost_tokens,
        summary_usage=summary_usage)
    _adoption_econ = ports.cache_economics(
        task, tokens_before=tokens_before,
        candidate_tokens=_economic_candidate_tokens,
        summary_usage_tokens=0)

    verdict = _rust_bridge.call('policy_evaluate_candidate', {
        'tokens_before': int(tokens_before),
        'candidate_tokens': int(candidate_tokens),
        'restored_reserve': int(_restored_context_reserve),
        'accounting_econ': _json_safe_econ(_accounting_econ),
        'adoption_econ': _json_safe_econ(_adoption_econ),
        'payback_limit': float(policy.payback_limit),
        'payback_policy': policy.payback_policy,
        'summary_cost_tokens': int(_summary_cost_tokens),
        'min_reduction_ratio': float(_AUTO_COMPACT_MIN_REDUCTION_RATIO),
    })
    accounting = _restore_inf_payback(dict(verdict['accounting']))
    adoption = _restore_inf_payback(dict(verdict['adoption']))
    if not verdict['admitted']:
        reason = str(verdict['reason'])
        if isinstance(result_meta, dict):
            rm = dict(verdict['resultMeta'])
            rm['economics'] = accounting
            rm['adoptionEconomics'] = adoption
            result_meta.update(rm)
        if reason == 'low_yield':
            logger.info(
                '%s [Compact] Proactive candidate rejected: projected=%d '
                'before=%d realized_reduction=%.1f%% < %.1f%% — preserving '
                'messages and cache prefix',
                log_prefix, candidate_tokens, tokens_before,
                float(verdict['realizedReduction']) * 100,
                _AUTO_COMPACT_MIN_REDUCTION_RATIO * 100)
        else:
            logger.info(
                '%s [Compact] Proactive candidate rejected: projected=%d '
                'before=%d dropped=%d cache_read=%d rewrite=%d '
                'summary_cost_sunk=%d future_payback=%.2f rounds > %.2f — '
                'preserving cache prefix',
                log_prefix, candidate_tokens, tokens_before,
                adoption['dropped_tokens'], adoption['cache_read_tokens'],
                adoption['cache_rewrite_tokens'], _summary_cost_tokens,
                adoption['payback_rounds'], policy.payback_limit)
        ports.defer_retry(task, tokens_before, reason=reason, economics=accounting)
        return str(verdict['message'])

    return CandidateEconomics(
        summary_cost_tokens=int(verdict['summaryCostTokens']),
        accounting=accounting, adoption=adoption,
    )
