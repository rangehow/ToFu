"""Versioned JSONL contract for reproducible agent benchmark runs (pure-Rust backed)."""

from __future__ import annotations

from dataclasses import dataclass
import json
import math
import os
from pathlib import Path
import platform
import subprocess
import sys
import threading
import time
from typing import Any, Iterable

from lib._core_lib_rust_bridge import RustRpcError, call as _rust_call
from lib.log import get_logger


logger = get_logger(__name__)
CONTRACT_VERSION = 'tofu-benchmark/v1'
CONTRACT_VERSION_V2 = 'tofu-benchmark/v2'
RELEASE_ACCEPTANCE_POLICY = 'tofu-long-agent-quality-first/v1'
KIMI_K3_PRICE_CARD = {
    'currency': 'USD',
    'inputUsdPerMillion': 2.76,
    'outputUsdPerMillion': 13.81,
    'cacheReadUsdPerMillion': 0.276,
    'cacheReadMultiplier': 0.10,
    'snapshot': 'kimi-k3-2026-08-24',
}
RELEASE_TASK_MATRIX_V2 = {
    ('software_engineering', 'swe-bench-verified'): 500,
    ('software_engineering', 'terminal-bench-2.1'): 89 * 5,
    ('integrated_multi_tool', 'frozen-integrated-tools'): 200,
    ('long_continuity', 'frozen-continuity'): 200,
    ('frozen_research', 'frozen-source-packs'): 200,
    ('long_writing', 'frozen-writing'): 200,
    ('fault_recovery', 'frozen-fault-recovery'): 100,
}
DEFAULT_HARD_BUDGET_USD = 1500.0
DEFAULT_PAUSE_BUDGET_USD = 1200.0
_RECORD_TYPES = frozenset({'manifest', 'task', 'attempt', 'summary'})
_PROMPT_PROFILE_ARM_EXPECTATIONS = {
    'prompt_lean_kimi': 'lean',
    'prompt_ablate_url': 'lean_no_url',
    'prompt_ablate_safety': 'lean_no_safety',
    'prompt_ablate_tools': 'lean_no_tools',
    'prompt_ablate_output': 'lean_no_output',
    'prompt_ablate_autonomy': 'lean_no_autonomy',
    'combined_v2': 'lean',
}
_ORCHESTRATION_EVIDENCE_ARMS = frozenset({
    'orchestration_v2', 'combined_v2',
})


class BenchmarkContractError(ValueError):
    pass


def _json_safe(obj: Any) -> Any:
    if isinstance(obj, float) and not math.isfinite(obj):
        return 'NaN' if math.isnan(obj) else ('Infinity' if obj > 0 else '-Infinity')
    if isinstance(obj, dict):
        return {k: _json_safe(v) for k, v in obj.items()}
    if isinstance(obj, (list, tuple)):
        return [_json_safe(v) for v in obj]
    return obj


def _bench_call(op: str, payload: dict):
    try:
        return _rust_call(op, _json_safe(payload), sanitize=False, strict=True)
    except RustRpcError as exc:
        if exc.error_type == 'BenchmarkContractError':
            raise BenchmarkContractError(exc.message) from None
        raise
    except ValueError as exc:
        raise BenchmarkContractError(str(exc)) from exc


@dataclass(frozen=True)
class BenchmarkRecordV2:
    """Validated immutable wrapper for one v2 JSONL record."""

    value: dict[str, Any]

    def __post_init__(self) -> None:
        detached = json.loads(json.dumps(
            self.value, ensure_ascii=False, allow_nan=False,
            sort_keys=True, default=str))
        validate_record(detached)
        if detached.get('contractVersion') != CONTRACT_VERSION_V2:
            raise BenchmarkContractError('BenchmarkRecordV2 requires v2')
        object.__setattr__(self, 'value', detached)

    def to_dict(self) -> dict[str, Any]:
        return json.loads(json.dumps(self.value, ensure_ascii=False))


def environment_snapshot(*, cwd: str | None = None,
                         extra: dict | None = None) -> dict:
    """Return a credential-free, reproducibility-oriented environment view."""
    root = os.path.abspath(cwd or os.getcwd())
    snapshot = {
        'capturedAt': int(time.time() * 1000),
        'cwd': root,
        'python': sys.version.split()[0],
        'platform': platform.platform(),
        'machine': platform.machine(),
    }
    try:
        snapshot['gitCommit'] = subprocess.check_output(
            ['git', 'rev-parse', 'HEAD'], cwd=root, text=True,
            stderr=subprocess.DEVNULL, timeout=5).strip()
        snapshot['gitDirty'] = bool(subprocess.check_output(
            ['git', '--no-optional-locks', 'status', '--porcelain'], cwd=root, text=True,
            stderr=subprocess.DEVNULL, timeout=5).strip())
    except (OSError, subprocess.SubprocessError) as exc:
        logger.debug('[Benchmark] Git environment snapshot unavailable: %s', exc)
        snapshot['gitCommit'] = ''
        snapshot['gitDirty'] = None
    if extra:
        snapshot['extra'] = dict(extra)
    return snapshot


def build_manifest(*, run_id: str, dataset: str, tasks: Iterable[str],
                   agent: str, agent_version: str, model: str, effort: str,
                   experiment_arm: str, timeout_seconds: int,
                   network_policy: str, max_infra_retries: int = 1,
                   single_agent: bool = True,
                   hard_budget_usd: float = DEFAULT_HARD_BUDGET_USD,
                   pause_budget_usd: float = DEFAULT_PAUSE_BUDGET_USD,
                   environment: dict | None = None) -> dict:
    record = {
        'contractVersion': CONTRACT_VERSION,
        'recordType': 'manifest',
        'runId': str(run_id),
        'createdAt': int(time.time() * 1000),
        'dataset': str(dataset),
        'taskIds': [str(task_id) for task_id in tasks],
        'agent': {'name': str(agent), 'version': str(agent_version)},
        'model': str(model),
        'effort': str(effort),
        'experimentArm': str(experiment_arm),
        'limits': {
            'timeoutSeconds': max(1, int(timeout_seconds)),
            'networkPolicy': str(network_policy),
            'singleAgent': bool(single_agent),
            'maxInfrastructureRetries': max(0, int(max_infra_retries)),
            'hardBudgetUsd': float(hard_budget_usd),
            'pauseBudgetUsd': float(pause_budget_usd),
        },
        'environment': dict(environment or environment_snapshot()),
    }
    validate_record(record)
    return record


def build_task_record(*, run_id: str, dataset: str, task_id: str,
                      agent: str, agent_version: str, model: str,
                      effort: str, experiment_arm: str,
                      oracle_passed: bool | None, oracle_type: str,
                      final_patch: str, test_result: dict,
                      round_usage: list, prefix_fingerprints: list,
                      cost: dict, latency_ms: int,
                      infrastructure_error: dict | None = None,
                      environment: dict | None = None,
                      context_telemetry: dict | None = None,
                      compactions: list | None = None,
                      artifacts: list | None = None) -> dict:
    record = {
        'contractVersion': CONTRACT_VERSION,
        'recordType': 'task',
        'runId': str(run_id),
        'completedAt': int(time.time() * 1000),
        'dataset': str(dataset),
        'taskId': str(task_id),
        'agent': {'name': str(agent), 'version': str(agent_version)},
        'model': str(model),
        'effort': str(effort),
        'experimentArm': str(experiment_arm),
        'oracle': {'passed': oracle_passed, 'type': str(oracle_type)},
        'finalPatch': str(final_patch or ''),
        'tests': dict(test_result or {}),
        'roundUsage': list(round_usage or []),
        'prefixFingerprints': list(prefix_fingerprints or []),
        'cost': dict(cost or {}),
        'latencyMs': max(0, int(latency_ms or 0)),
        'infrastructureError': (dict(infrastructure_error)
                                if infrastructure_error else None),
        'contextTelemetry': dict(context_telemetry or {}),
        'compactions': list(compactions or []),
        'artifacts': list(artifacts or []),
    }
    if environment is not None:
        record['environment'] = dict(environment)
    validate_record(record)
    return record


def build_manifest_v2(
    *, run_id: str, harness: dict, agent: dict, provider_face: str,
    provider_slot_id: str, thinking: str, experiment_arm: str,
    tool_permissions: dict, prompt_digest: str, tool_schema_digest: str,
    dataset_snapshot: dict, task_table: Iterable[dict], sandbox: dict,
    retry_rule: dict, artifact_limits: dict, timeout_seconds: int,
    maximum_infrastructure_failure_rate: float,
    price_card: dict | None = None, environment: dict | None = None,
    pair_id: str = '', comparison_role: str = '',
) -> dict:
    tasks = [dict(row) for row in task_table]
    record = {
        'contractVersion': CONTRACT_VERSION_V2,
        'recordType': 'manifest',
        'runId': str(run_id),
        'createdAt': int(time.time() * 1000),
        'harness': dict(harness),
        'agent': dict(agent),
        'model': 'kimi-k3',
        'providerFace': str(provider_face),
        'providerSlotId': str(provider_slot_id),
        'thinking': str(thinking),
        'experimentArm': str(experiment_arm),
        'pairId': str(pair_id),
        'comparisonRole': str(comparison_role),
        'toolPermissions': dict(tool_permissions),
        'promptDigest': str(prompt_digest),
        'toolSchemaDigest': str(tool_schema_digest),
        'datasetSnapshot': dict(dataset_snapshot),
        'taskIds': [str(row.get('taskId') or '') for row in tasks],
        'tasks': tasks,
        'priceCard': dict(price_card or KIMI_K3_PRICE_CARD),
        'sandbox': dict(sandbox),
        'retryRule': dict(retry_rule),
        'artifactLimits': dict(artifact_limits),
        'limits': {
            'timeoutSeconds': max(1, int(timeout_seconds)),
            'maximumInfrastructureFailureRate': float(maximum_infrastructure_failure_rate),
            'costBudgetUsd': None,
            'costBudgetPolicy': 'unlimited_preregistered_shape',
        },
        'comparisonControls': {
            'codexVersion': '0.149.1',
            'codexEphemeral': True,
            'codexIgnoreUserConfig': True,
            'remoteCompactionV2': False,
            'compactEndpointRequestsInvalidateTrial': True,
            'proxyAdditionalModelCalls': 0,
            'formalLatencyUsesCodexFavoredCorrectedValue': True,
        },
        'environment': dict(environment or environment_snapshot()),
    }
    validate_record(record)
    return record


def build_task_record_v2(
    *, run_id: str, dataset: str, family: str, task_id: str,
    agent: dict, provider_face: str, provider_slot_id: str, thinking: str,
    experiment_arm: str, oracle: dict, rounds: list, context_blocks: list,
    tool_schemas: list, tool_results: list, compactions: list,
    call_graph: list, retries: list, cost: dict, latency: dict,
    incidents: list | None = None, judges: list | None = None,
    infrastructure_error: dict | None = None, final_output_digest: str = '',
    environment: dict | None = None,
    orchestration_decisions: list | None = None,
    artifacts: list | None = None, completed_at: int | None = None,
) -> dict:
    if completed_at is not None and (
        isinstance(completed_at, bool)
        or not isinstance(completed_at, int)
        or completed_at < 0
    ):
        raise BenchmarkContractError(
            'task completed_at must be a non-negative integer timestamp')
    record = {
        'contractVersion': CONTRACT_VERSION_V2,
        'recordType': 'task',
        'runId': str(run_id),
        'completedAt': int(time.time() * 1000) if completed_at is None else int(completed_at),
        'dataset': str(dataset),
        'family': str(family),
        'taskId': str(task_id),
        'agent': dict(agent),
        'model': 'kimi-k3',
        'providerFace': str(provider_face),
        'providerSlotId': str(provider_slot_id),
        'thinking': str(thinking),
        'experimentArm': str(experiment_arm),
        'oracle': dict(oracle),
        'rounds': list(rounds),
        'roundUsage': [dict(row.get('usage') or {}) for row in rounds],
        'contextBlocks': list(context_blocks),
        'toolSchemas': list(tool_schemas),
        'toolResults': list(tool_results),
        'compactions': list(compactions),
        'callGraph': list(call_graph),
        'retries': list(retries),
        'orchestrationDecisions': list(orchestration_decisions or []),
        'cost': {
            **dict(cost),
            'agentCostIncludesFailedAndCompactionCalls': True,
            'simulatorAndJudgeExcluded': True,
        },
        'latency': dict(latency),
        'incidents': list(incidents or []),
        'judges': list(judges or []),
        'artifacts': list(artifacts or []),
        'infrastructureError': dict(infrastructure_error) if infrastructure_error else None,
        'finalOutputDigest': str(final_output_digest),
    }
    if environment is not None:
        record['environment'] = dict(environment)
    validate_record(record)
    return record


def _validate_task_orchestration_adoption(record: dict) -> None:
    arm = str(record.get('experimentArm') or '')
    if arm not in _ORCHESTRATION_EVIDENCE_ARMS:
        return
    decisions = record.get('orchestrationDecisions') or []
    if not decisions:
        raise BenchmarkContractError(
            f'v2 task arm {arm} requires orchestration decision evidence')
    from lib.orchestration.adoption import validate_public_orchestration_decision
    for index, decision in enumerate(decisions):
        try:
            validate_public_orchestration_decision(decision)
        except (TypeError, ValueError) as exc:
            raise BenchmarkContractError(
                f'v2 task orchestration decision {index} is invalid: {exc}'
            ) from exc


def validate_record(record: Any) -> None:
    _bench_call('bench.validate_record', {'record': record})
    if (isinstance(record, dict)
            and record.get('recordType') == 'task'
            and record.get('contractVersion') == CONTRACT_VERSION_V2):
        _validate_task_orchestration_adoption(record)


def validate_release_task_matrix_v2(task_table: Iterable[dict]) -> dict:
    return dict(_bench_call('bench.validate_release_task_matrix_v2', {
        'task_table': list(task_table),
    }))


def infrastructure_retry_allowed(*, failure_class: str, attempt: int,
                                 max_infra_retries: int) -> bool:
    return (str(failure_class).lower() == 'infrastructure'
            and int(attempt) <= int(max_infra_retries))


def canonical_benchmark_usage(usage: dict, *, usage_format: str = 'provider') -> dict[str, int]:
    return dict(_bench_call('bench.canonical_usage', {
        'usage': usage, 'usage_format': str(usage_format),
    }))


def public_price_cost_from_usage(usage: dict | None, pricing: dict, *,
                                 usage_format: str = 'provider') -> dict:
    return dict(_bench_call('bench.public_price_cost', {
        'usage': usage, 'pricing': dict(pricing), 'usage_format': str(usage_format),
    }))


def paired_quality_interval(candidate: Iterable[bool],
                            baseline: Iterable[bool], *,
                            confidence: float = 0.95,
                            noninferiority_margin: float = 0.0) -> dict:
    return dict(_bench_call('bench.paired_quality_interval', {
        'candidate': [bool(v) for v in candidate],
        'baseline': [bool(v) for v in baseline],
        'confidence': float(confidence),
        'noninferiority_margin': float(noninferiority_margin),
    }))


def acceptance_decision(*, candidate_oracles: Iterable[bool],
                        baseline_oracles: Iterable[bool],
                        candidate_public_cost_usd: float,
                        baseline_public_cost_usd: float,
                        candidate_p90_latency_ms: float,
                        baseline_p90_latency_ms: float,
                        quality_noninferiority_margin: float = 0.05) -> dict:
    return dict(_bench_call('bench.acceptance_decision', {
        'candidate_oracles': [bool(v) for v in candidate_oracles],
        'baseline_oracles': [bool(v) for v in baseline_oracles],
        'candidate_cost': candidate_public_cost_usd,
        'baseline_cost': baseline_public_cost_usd,
        'candidate_p90': candidate_p90_latency_ms,
        'baseline_p90': baseline_p90_latency_ms,
        'margin': float(quality_noninferiority_margin),
    }))


def acceptance_decision_v2(
    *, candidate_by_family: dict[str, Iterable[bool]],
    baseline_by_family: dict[str, Iterable[bool]],
    task_table: Iterable[dict],
    candidate_agent_cost_usd: float, baseline_agent_cost_usd: float,
    candidate_p90_oracle_ready_ms: float, baseline_p90_oracle_ready_ms: float,
    candidate_critical_incidents: int,
    judge_passes: dict[str, bool],
    infrastructure_failure_rate: float,
    maximum_infrastructure_failure_rate: float,
    candidate_orchestration_adoption: dict,
) -> dict:
    return dict(_bench_call('bench.acceptance_decision_v2', {
        'candidate_by_family': {
            k: [bool(v) for v in vals] for k, vals in candidate_by_family.items()
        } if isinstance(candidate_by_family, dict) else candidate_by_family,
        'baseline_by_family': {
            k: [bool(v) for v in vals] for k, vals in baseline_by_family.items()
        } if isinstance(baseline_by_family, dict) else baseline_by_family,
        'task_table': [dict(row) for row in task_table],
        'candidate_cost': candidate_agent_cost_usd,
        'baseline_cost': baseline_agent_cost_usd,
        'candidate_p90': candidate_p90_oracle_ready_ms,
        'baseline_p90': baseline_p90_oracle_ready_ms,
        'candidate_critical_incidents': int(candidate_critical_incidents),
        'judge_passes': dict(judge_passes),
        'infra_failure_rate': infrastructure_failure_rate,
        'max_infra_failure_rate': maximum_infrastructure_failure_rate,
        'adoption': candidate_orchestration_adoption,
    }))


def budget_status(spent_usd: float, *, predicted_remaining_usd: float = 0,
                  hard_budget_usd: float = DEFAULT_HARD_BUDGET_USD,
                  pause_budget_usd: float = DEFAULT_PAUSE_BUDGET_USD) -> dict:
    return dict(_bench_call('bench.budget_status', {
        'spent_usd': float(spent_usd or 0),
        'predicted_remaining_usd': float(predicted_remaining_usd or 0),
        'hard_budget_usd': float(hard_budget_usd),
        'pause_budget_usd': float(pause_budget_usd),
    }))


class BenchmarkJsonlWriter:
    """Thread-safe, fsync-backed append writer for benchmark evidence."""

    def __init__(self, path: str | os.PathLike[str]):
        self.path = Path(path)
        self._lock = threading.Lock()

    def append(self, record: dict) -> None:
        validate_record(record)
        payload = json.dumps(record, ensure_ascii=False,
                             separators=(',', ':'), sort_keys=True) + '\n'
        self.path.parent.mkdir(parents=True, exist_ok=True)
        with self._lock:
            existing_run_id = None
            has_records = self.path.exists() and self.path.stat().st_size > 0
            if has_records:
                try:
                    with self.path.open('r', encoding='utf-8') as existing:
                        first = json.loads(existing.readline())
                    validate_record(first)
                except (json.JSONDecodeError, BenchmarkContractError) as exc:
                    raise BenchmarkContractError(
                        f'existing JSONL manifest is invalid: {exc}') from exc
                if first.get('recordType') != 'manifest':
                    raise BenchmarkContractError(
                        'first JSONL record must be a manifest')
                existing_run_id = first.get('runId')
            if not has_records and record.get('recordType') != 'manifest':
                raise BenchmarkContractError(
                    'first JSONL record must be a manifest')
            if has_records and record.get('recordType') == 'manifest':
                raise BenchmarkContractError(
                    'a JSONL run may contain only one manifest')
            if existing_run_id and record.get('runId') != existing_run_id:
                raise BenchmarkContractError(
                    'record.runId must match the manifest runId')
            with self.path.open('a', encoding='utf-8') as handle:
                handle.write(payload)
                handle.flush()
                os.fsync(handle.fileno())


def read_jsonl(path: str | os.PathLike[str]) -> list[dict]:
    records = []
    with Path(path).open('r', encoding='utf-8') as handle:
        for line_number, line in enumerate(handle, 1):
            if not line.strip():
                continue
            try:
                record = json.loads(line)
                validate_record(record)
            except (json.JSONDecodeError, BenchmarkContractError) as exc:
                raise BenchmarkContractError(
                    f'invalid JSONL record at line {line_number}: {exc}') from exc
            records.append(record)
    return records


__all__ = [
    'BenchmarkContractError', 'BenchmarkJsonlWriter', 'BenchmarkRecordV2',
    'CONTRACT_VERSION', 'CONTRACT_VERSION_V2', 'KIMI_K3_PRICE_CARD',
    'RELEASE_TASK_MATRIX_V2', 'RELEASE_ACCEPTANCE_POLICY',
    'DEFAULT_HARD_BUDGET_USD', 'DEFAULT_PAUSE_BUDGET_USD', 'budget_status',
    'acceptance_decision', 'acceptance_decision_v2',
    'build_manifest', 'build_manifest_v2', 'build_task_record',
    'build_task_record_v2',
    'environment_snapshot',
    'infrastructure_retry_allowed', 'read_jsonl', 'validate_record',
    'validate_release_task_matrix_v2',
    'paired_quality_interval', 'public_price_cost_from_usage',
]
