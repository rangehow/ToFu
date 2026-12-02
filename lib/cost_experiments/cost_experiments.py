"""Conversation-sticky A/B policy and real-cost rollups.

All pure config normalization, lifecycle transitions, assignment envelopes,
outcome construction, row projection, and cohort/report aggregation execute in
pure Rust via ``tofu-core-utils`` (``ce_*`` ops). Python keeps only thin API
wrappers, process-local caches, and live plugin/pricing/config I/O seams.
"""

from __future__ import annotations

import copy
import os
import threading
import time
from typing import Any

from lib.config_dir import config_path
from lib.error_envelope import BadRequest, _rust_bridge as _rb
from lib.experiments.builtin_context_cost import (
    CONTROL_POLICY, OPTIMIZED_POLICY, context_cost_spec,
)
from lib.experiments.contracts import ExperimentContractError, validate_resolved_spec
from lib.experiments.registry import registry as experiment_registry
from lib.experiments.service import (
    analyze_experiment, assign_experiment,
    compile_experiment_application, compile_metric_extractor,
)
from lib.log import get_logger

logger = get_logger(__name__)

_DEFAULT_EXPERIMENT_ID = 'context-cost-v1'
_ARM_POLICIES = {'control': CONTROL_POLICY, 'optimized': OPTIMIZED_POLICY}
_LIFECYCLES = {'draft', 'running', 'sealed'}
_TASK_OUTCOME_KEYS = (
    'id', '_benchmark', 'benchmark', 'agentVersion', 'thinkingDepth',
    '_publicPriceCost', '_contextTelemetryRounds', '_contextCompactionEvents',
    '_toolExposureTelemetry', '_mcpSearchCount', '_mcpSearchMissCount',
    '_contextEvidenceArchives',
)
_CONFIG_CACHE_LOCK = threading.Lock()
_CONFIG_CACHE: dict[str, Any] = {'mtime_ns': None, 'config': None}
_APPLICATION_CACHE_LOCK = threading.Lock()
_APPLICATION_CACHE: dict[str, Any] = {'key': None, 'apply': None}


class CostExperimentTransitionError(ValueError):
    """Raised when an existing experiment ID would change assignment rules."""


_rb.register_error_type(
    'CostExperimentBadRequest',
    lambda resp, msg: BadRequest(msg, field=str(resp.get('field') or '')),
)
_rb.register_error_type(
    'CostExperimentTransitionError',
    lambda _resp, msg: CostExperimentTransitionError(msg),
)


def _emit_logs(logs: list[dict[str, str]]) -> None:
    for entry in logs:
        msg = entry.get('message') or ''
        (logger.error if entry.get('level') == 'error' else logger.warning)('%s', msg)


def normalize_cost_experiment_config(raw: Any, *, strict: bool = False) -> dict:
    """Return the complete, validated low-code experiment configuration."""
    raw_is_dict = isinstance(raw, dict)
    parsed = _rb.call(
        'ce_normalize_config_parse',
        _rb.sanitize_json(
            {'raw': raw if raw_is_dict else None, 'raw_is_dict': raw_is_dict, 'strict': strict},
            nonjson_as_null=False,
        ),
    )
    _emit_logs(parsed.get('logs') or [])
    arm_policies = {name: dict(policy) for name, policy in _ARM_POLICIES.items()}
    try:
        current_spec = context_cost_spec(
            experiment_id=parsed['experiment_id'],
            traffic_percent=parsed['traffic_percent'],
            treatment_percent=parsed['treatment_percent'],
            minimum_sample_size=parsed['min_sample_size'],
        )
    except (ExperimentContractError, RuntimeError, ValueError) as exc:
        if strict:
            raise ValueError(f'experiment capability resolution failed: {exc}') from exc
        logger.error('[CostExperiment] capability resolution failed; disabling: %s', exc, exc_info=True)
        return _rb.call('ce_normalize_config_finalize', {
            'parsed': parsed, 'strict': False, 'arm_policies': arm_policies, 'capability_failed': True,
        })['config']

    persisted_spec, persisted_spec_invalid = None, False
    if parsed['needs_validate_spec']:
        try:
            persisted_spec = validate_resolved_spec(raw['spec'])
        except ExperimentContractError as exc:
            if strict:
                raise BadRequest(f'invalid persisted experiment spec: {exc}', field='spec') from exc
            persisted_spec_invalid = True
            logger.error('[CostExperiment] invalid persisted spec; disabling: %s', exc)

    finalized = _rb.call('ce_normalize_config_finalize', {
        'parsed': parsed, 'strict': strict, 'arm_policies': arm_policies,
        'capability_failed': False, 'current_spec': current_spec,
        'persisted_spec': persisted_spec, 'persisted_spec_invalid': persisted_spec_invalid,
    })
    _emit_logs(finalized.get('logs') or [])
    return finalized['config']


def _load_cached_cost_experiment_config() -> dict:
    """Return the read-only process cache used by the turn hot path."""
    from lib.json_store import read_json

    path = config_path('server_config.json')
    try:
        mtime_ns = os.stat(path).st_mtime_ns
    except OSError as exc:
        logger.debug('[CostExperiment] server_config stat failed: %s', exc)
        saved = read_json(path, default={})
        return normalize_cost_experiment_config(
            saved.get('cost_experiment') if isinstance(saved, dict) else {})
    with _CONFIG_CACHE_LOCK:
        if _CONFIG_CACHE['mtime_ns'] == mtime_ns and _CONFIG_CACHE['config'] is not None:
            return _CONFIG_CACHE['config']
    saved = read_json(path, default={})
    config = normalize_cost_experiment_config(
        saved.get('cost_experiment') if isinstance(saved, dict) else {})
    with _CONFIG_CACHE_LOCK:
        _CONFIG_CACHE['mtime_ns'] = mtime_ns
        _CONFIG_CACHE['config'] = config
    return config


def load_cost_experiment_config() -> dict:
    """Load a detached active experiment block from shared server config."""
    return copy.deepcopy(_load_cached_cost_experiment_config())


def _compiled_cost_application(spec: dict):
    """Return a generation-aware application plan for the turn hot path."""
    providers = experiment_registry(discover=False)
    key = (str(spec.get('specDigest') or ''), providers.generation)
    with _APPLICATION_CACHE_LOCK:
        if _APPLICATION_CACHE['key'] == key and _APPLICATION_CACHE['apply'] is not None:
            return _APPLICATION_CACHE['apply']
        application = compile_experiment_application(spec, provider_registry=providers)
        _APPLICATION_CACHE['key'] = key
        _APPLICATION_CACHE['apply'] = application
        return application


def validate_cost_experiment_transition(
    previous_raw: Any, next_config: dict, *, now_ms: int | None = None,
) -> dict:
    """Keep one experiment ID bound to one immutable routing shape."""
    current = normalize_cost_experiment_config(next_config, strict=True)
    previous = (normalize_cost_experiment_config(previous_raw)
                if isinstance(previous_raw, dict) and previous_raw else None)
    return _rb.call('ce_validate_transition', {
        'previous': previous, 'current': current,
        'transition_time': int(now_ms or time.time() * 1000),
    })


def assign_cost_experiment(config: dict, conv_id: str, *, owner_id: Any) -> dict:
    """Return a deterministic conversation-level assignment record."""
    cfg = normalize_cost_experiment_config(config)
    check = _rb.call('ce_assignment_envelope', {
        'config': cfg, 'mode': 'assign', 'conv_id': str(conv_id or ''),
    })
    if not check['proceed']:
        return check['assignment']
    try:
        record = assign_experiment(cfg['spec'], owner_id=owner_id, unit_id=check['conv_id'])
        return {**record, 'experiment_id': record.get('experimentId')}
    except ValueError as exc:
        logger.error('[CostExperiment] invalid assignment identity: %s', exc)
        return _rb.call('ce_assignment_envelope', {
            'config': cfg, 'mode': 'missing_owner_assign',
        })['assignment']


def apply_cost_experiment(
    task: dict, request_config: dict, *, experiment_config: dict | None = None,
) -> dict:
    """Apply the assigned arm to a shallow copy of the request config."""
    exp = (normalize_cost_experiment_config(experiment_config)
           if experiment_config is not None else _load_cached_cost_experiment_config())
    if not exp['enabled']:
        return request_config
    owner_id = task.get('_userId')
    check = _rb.call('ce_assignment_envelope', {
        'config': exp, 'mode': 'apply',
        'owner_missing': owner_id in (None, ''), 'conv_id': str(task.get('convId') or ''),
    })
    if not check['proceed']:
        if check.get('attach'):
            task['_costExperiment'] = check['assignment']
        return request_config
    try:
        application = _compiled_cost_application(exp['spec'])
    except (RuntimeError, TypeError, ValueError) as exc:
        logger.error('[CostExperiment] application plan unavailable: %s', exc, exc_info=True)
        task['_costExperiment'] = _rb.call(
            'ce_assignment_envelope', {'config': exp, 'mode': 'application_failed'},
        )['assignment']
        return request_config
    updated, assignment = application(
        owner_id=owner_id, unit_id=check['conv_id'], request_config=request_config)
    assignment = {**assignment, 'experiment_id': assignment.get('experimentId')}
    task['_costExperiment'] = assignment
    if assignment.get('exposureStatus') != 'applied':
        return request_config
    task['config'] = updated
    logger.debug('[CostExperiment] task=%s conv=%s experiment=%s arm=%s',
                 str(task.get('id') or ''), str(task.get('convId') or ''),
                 assignment['experiment_id'], assignment['arm'])
    return dict(updated)


def _slim_task(task: Any) -> dict[str, Any] | None:
    if not isinstance(task, dict):
        return None
    slim: dict[str, Any] = {k: task[k] for k in _TASK_OUTCOME_KEYS if k in task}
    if isinstance(task.get('config'), dict):
        cfg = task['config']
        slim['config'] = {k: cfg[k] for k in ('benchmark', 'reasoning_effort', 'thinkingDepth', 'effort') if k in cfg}
    if task.get('_infrastructureError') is not None:
        slim['_infrastructureError'] = str(task['_infrastructureError'])
    return slim


def _usage_parts(usage: Any) -> dict[str, int]:
    from lib.cost import normalize_usage, split_input_tokens
    u = usage if isinstance(usage, dict) else {}
    uncached, total_input = split_input_tokens(u)
    return {**normalize_usage(u), 'uncached': uncached, 'total_input': total_input}


def _legacy_pricing_provenance(cost: Any, model: str, provider_id: str) -> list[Any] | None:
    if not model or (isinstance(cost, dict) and str(cost.get('pricingSource') or '')):
        return None
    try:
        from lib.pricing import QWEN_PRICING_CNY, lookup_pricing
        if 'qwen' in model.lower():
            hit = model in QWEN_PRICING_CNY
            return [hit, 'legacy_qwen_tier' if hit else 'legacy_qwen_default_estimate']
        matched = lookup_pricing(model, provider_id or None)
        return [matched is not None, 'legacy_resolved' if matched else 'legacy_default_estimate']
    except Exception as exc:
        logger.warning('[CostExperiment] pricing provenance lookup failed for '
                       'model=%s provider=%s: %s', model, provider_id, exc)
        return [False, 'provenance_error']


def build_cost_experiment_outcome(
    assignment: dict | None, *, usage: dict | None, cost: dict | None,
    api_rounds: list | None, finish_reason: str | None, error: Any,
    elapsed_ms: int | float | None, compactions: int = 0, model: str = '',
    provider_id: str = '', completed_at_ms: int | None = None,
    oracle_passed: bool | None = None, oracle_type: str = '', dataset: str = '',
    benchmark_task_id: str = '', agent_version: str = '', effort: str = '',
    experiment_arm: str = '', public_price_cost: Any = None,
    context_rounds: list | None = None, compaction_events: list | None = None,
    tool_exposure: dict | None = None, mcp_searches: int = 0,
    mcp_search_misses: int = 0, evidence_archives: list | None = None,
    infrastructure_error: Any = None, task: dict | None = None,
) -> dict | None:
    """Attach observable outcome metrics to one assigned task."""
    slim_task = _slim_task(task)
    if not isinstance(assignment, dict):
        if not (slim_task and (slim_task.get('_benchmark') or slim_task.get('benchmark')
                               or (slim_task.get('config') or {}).get('benchmark'))):
            return None
        needs_metrics = True
    else:
        needs_metrics = assignment.get('status') == 'assigned'
    rounds = list(api_rounds) if isinstance(api_rounds, list) else []
    payload = {
        'assignment': assignment if isinstance(assignment, dict) else None,
        'task': slim_task,
        'usage_parts': _usage_parts(usage) if needs_metrics else None,
        'round_usage_parts': [
            _usage_parts(r.get('usage')) if isinstance(r, dict) else None for r in rounds
        ] if needs_metrics else [],
        'cost': cost if isinstance(cost, dict) else {},
        'pricing_provenance': (
            _legacy_pricing_provenance(cost, str(model or ''), str(provider_id or ''))
            if needs_metrics else None
        ),
        'api_rounds': rounds, 'finish_reason': finish_reason, 'has_error': bool(error),
        'elapsed_ms': elapsed_ms, 'compactions': compactions, 'model': model,
        'provider_id': provider_id, 'completed_at_ms': int(completed_at_ms or time.time() * 1000),
        'oracle_passed': oracle_passed, 'oracle_type': oracle_type, 'dataset': dataset,
        'benchmark_task_id': benchmark_task_id, 'agent_version': agent_version,
        'effort': effort, 'experiment_arm': experiment_arm, 'public_price_cost': public_price_cost,
        'context_rounds': context_rounds, 'compaction_events': compaction_events,
        'tool_exposure': tool_exposure, 'mcp_searches': mcp_searches,
        'mcp_search_misses': mcp_search_misses, 'evidence_archives': evidence_archives,
        'infrastructure_error': str(infrastructure_error) if infrastructure_error is not None else None,
    }
    return _rb.call('ce_build_outcome', payload, sanitize=True)


def build_task_cost_experiment_outcome(task: dict) -> dict | None:
    """Build a terminal task outcome before its task-results row is written."""
    cost = task.get('cost') if isinstance(task.get('cost'), dict) else None
    if cost is None and task.get('usage'):
        from lib.cost import compute_cost
        cost = compute_cost(
            task.get('usage'), model_id=task.get('model') or '',
            provider_id=task.get('provider_id') or None,
        )
    return build_cost_experiment_outcome(
        task.get('_costExperiment'), usage=task.get('usage'), cost=cost,
        api_rounds=task.get('apiRounds'), finish_reason=task.get('finishReason'),
        error=task.get('error'),
        elapsed_ms=(time.time() - task.get('created_at', time.time())) * 1000,
        compactions=task.get('_costExperimentCompactions', 0),
        model=task.get('model') or '', provider_id=task.get('provider_id') or '', task=task,
    )


def task_outcome_report_rows(records: list) -> tuple[list, int]:
    """Project task-result outcome records into aggregator input rows."""
    src = records if isinstance(records, list) else list(records or [])
    res = _rb.call('ce_task_outcome_report_rows', {'records': src}, sanitize=True)
    for msg in res.get('warnings') or []:
        logger.warning('%s', msg)
    rows = [{
        'id': item['id'],
        'messages': [{
            'role': 'assistant',
            'costExperiment': (
                item['parsed_outcome'] if item['parsed_outcome'] is not None
                else src[item['source_index']]['outcome']
            ),
        }],
        'updated_at': item['updated_at'],
    } for item in res['items']]
    return rows, int(res['invalid'])


def _row_to_payload(row: Any) -> Any:
    if isinstance(row, dict):
        return row
    if hasattr(row, 'keys'):
        return dict(row)
    try:
        return {'id': row['id'], 'messages': row['messages'], 'updated_at': row['updated_at']}
    except (KeyError, TypeError, IndexError):
        return {'__malformed_row__': True}


def aggregate_cost_experiment_rows(
    rows: list, *, experiment_id: str, days: int, now_ms: int | None = None,
    min_sample_size: int = 20, experiment_spec: dict | None = None,
    analysis_closed: bool = False, analysis_start_ms: int = 0,
    analysis_sealed_ms: int = 0, truncated: bool = False, source_invalid_rows: int = 0,
) -> dict:
    """Aggregate outcomes and run the spec-pinned promotion analyzer."""
    now_ms_int = int(now_ms or time.time() * 1000)
    days_int = max(1, min(90, int(days or 14)))
    start_ms, sealed_ms = max(0, int(analysis_start_ms or 0)), max(0, int(analysis_sealed_ms or 0))
    analysis_setup_error, metric_extractor = '', None
    def _default_spec() -> dict:
        return context_cost_spec(
            experiment_id=experiment_id, traffic_percent=100,
            treatment_percent=50, minimum_sample_size=max(2, int(min_sample_size)),
        )
    try:
        resolved_spec = (validate_resolved_spec(experiment_spec)
                         if isinstance(experiment_spec, dict) else _default_spec())
        if resolved_spec['experimentId'] != experiment_id:
            raise ExperimentContractError('report spec experimentId does not match the requested run')
        min_sample_size = int(resolved_spec['analysis']['minimumSampleSizePerArm'])
        metric_extractor = compile_metric_extractor(resolved_spec)
    except (ExperimentContractError, RuntimeError, ValueError) as exc:
        analysis_setup_error = str(exc)
        logger.error('[CostExperiment] report spec unavailable: %s', exc, exc_info=True)
        resolved_spec = _default_spec()
        try:
            metric_extractor = compile_metric_extractor(resolved_spec)
        except (RuntimeError, TypeError, ValueError) as fallback_exc:
            logger.error('[CostExperiment] fallback metrics unavailable: %s', fallback_exc, exc_info=True)

    scan = _rb.call('ce_scan_experiment_rows', {
        'rows': [_row_to_payload(r) for r in (rows or [])],
        'experiment_id': experiment_id, 'days': days_int, 'now_ms': now_ms_int,
        'analysis_start_ms': start_ms, 'analysis_sealed_ms': sealed_ms,
        'source_invalid_rows': max(0, int(source_invalid_rows or 0)),
    }, sanitize=True)
    for msg in scan.get('warnings') or []:
        logger.warning('%s', msg)

    extracted: list[dict[str, Any]] = []
    for outcome in scan['extract_inputs']:
        try:
            if metric_extractor is None:
                raise RuntimeError('metric extraction plan is unavailable')
            extracted.append({'ok': True, 'values': metric_extractor(outcome)})
        except (RuntimeError, TypeError, ValueError) as exc:
            logger.warning('[CostExperiment] metric extraction failed: %s', exc)
            extracted.append({'ok': False, 'values': {}})

    fixed_horizon = int(resolved_spec['analysis']['maximumAssignmentUnits'])
    built = _rb.call('ce_build_analysis_input', {
        'state': scan['state'], 'extracted': extracted, 'experiment_id': experiment_id,
        'min_sample_size': int(min_sample_size), 'fixed_horizon': fixed_horizon,
        'spec_digest': str(resolved_spec['specDigest']),
        'analysis_closed': bool(analysis_closed), 'analysis_start_ms': start_ms,
        'analysis_sealed_ms': sealed_ms, 'truncated': bool(truncated),
    }, sanitize=True)
    analysis_error, decision = analysis_setup_error, None
    if not analysis_error:
        try:
            decision = analyze_experiment(resolved_spec, built['analysis_payload'])
        except (RuntimeError, TypeError, ValueError) as exc:
            analysis_error = str(exc)
            logger.error('[CostExperiment] analyzer unavailable: %s', exc, exc_info=True)
    return _rb.call('ce_finalize_report', {
        'report_shell': built['report_shell'], 'decision': decision,
        'analysis_error': analysis_error, 'analysis_closed': bool(analysis_closed),
        'analysis_start_ms': start_ms, 'analysis_sealed_ms': sealed_ms,
        'fixed_horizon_reached': built['fixed_horizon_reached'], 'fixed_horizon': fixed_horizon,
    }, sanitize=True)


__all__ = [
    'CostExperimentTransitionError', 'aggregate_cost_experiment_rows',
    'apply_cost_experiment', 'assign_cost_experiment', 'build_cost_experiment_outcome',
    'build_task_cost_experiment_outcome', 'load_cost_experiment_config',
    'normalize_cost_experiment_config', 'task_outcome_report_rows',
    'validate_cost_experiment_transition',
]
