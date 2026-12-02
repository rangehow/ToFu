"""Deterministic experiment assignment and guarded strategy application."""

from __future__ import annotations

import copy
from collections.abc import Callable, Mapping
from typing import Any

from lib.error_envelope import _rust_bridge
from lib.log import get_logger

from .contracts import validate_resolved_spec
from .registry import ExperimentPluginError, ExperimentRegistry, registry

logger = get_logger(__name__)


def _id_str(value: Any) -> str:
    return "" if value is None else str(value)


def _assign(spec: Any, owner_id: Any, unit_id: Any, *, validated: bool) -> dict[str, Any]:
    return _rust_bridge.call("exp_assign", {
        "spec": dict(spec) if isinstance(spec, Mapping) else spec,
        "owner_id": _id_str(owner_id), "unit_id": _id_str(unit_id),
        "validated": validated,
    })


def assign_experiment(spec: Mapping[str, Any], *, owner_id: Any, unit_id: Any) -> dict[str, Any]:
    """Return a deterministic assignment without applying its strategy."""
    return _assign(spec, owner_id, unit_id, validated=False)


def _require_provider_identity(reference: Mapping[str, Any], provider: Any) -> None:
    _rust_bridge.call("exp_check_provider_identity", {
        "reference": dict(reference), "version": provider.version,
        "implementation_digest": provider.implementation_digest,
    })


def _apply_assignment(
    assignment: dict[str, Any], request_config: Mapping[str, Any],
    provider_resolver: Callable[[Mapping[str, Any]], Any],
) -> tuple[Mapping[str, Any], dict[str, Any]]:
    if assignment["status"] != "assigned":
        return request_config, assignment
    strategy = assignment["strategy"]
    try:
        provider = provider_resolver(strategy)
        _require_provider_identity(strategy, provider)
        conflict_reason = provider.conflict(request_config)
        if conflict_reason:
            return request_config, _rust_bridge.call("exp_finalize_assignment", {
                "assignment": assignment, "outcome": "excluded", "reason": str(conflict_reason),
            })
        updated = provider.apply(
            copy.deepcopy(dict(request_config)), copy.deepcopy(dict(strategy["config"])),
        )
        if not isinstance(updated, Mapping):
            raise ExperimentPluginError("experiment strategy apply callback returned no object")
    except Exception as exc:
        logger.error(
            "[Experiments] strategy application failed experiment=%s arm=%s: %s",
            assignment["experimentId"], assignment.get("arm"), exc, exc_info=True,
        )
        return request_config, _rust_bridge.call(
            "exp_finalize_assignment", {"assignment": assignment, "outcome": "failed"},
        )
    return dict(updated), _rust_bridge.call(
        "exp_finalize_assignment", {"assignment": assignment, "outcome": "applied"},
    )


def apply_experiment(
    spec: Mapping[str, Any], *, owner_id: Any, unit_id: Any,
    request_config: Mapping[str, Any],
    provider_registry: ExperimentRegistry | None = None,
) -> tuple[Mapping[str, Any], dict[str, Any]]:
    """Assign and apply one strategy, failing safe with explicit contamination."""
    if not isinstance(request_config, Mapping):
        raise TypeError("request_config must be an object")
    assignment = assign_experiment(spec, owner_id=owner_id, unit_id=unit_id)
    providers = provider_registry or registry()
    return _apply_assignment(
        assignment, request_config,
        lambda s: providers.require_strategy(str(s["pluginId"]), str(s["strategyId"]), str(s["pluginVersion"])),
    )


def compile_experiment_application(
    spec: Mapping[str, Any], *, provider_registry: ExperimentRegistry | None = None,
) -> Callable[..., tuple[Mapping[str, Any], dict[str, Any]]]:
    """Compile a verified, reusable assignment/application hot-path plan."""
    plan = _rust_bridge.call(
        "exp_compile_application_plan",
        {"spec": dict(spec) if isinstance(spec, Mapping) else spec},
    )
    resolved, providers = plan["resolved"], provider_registry or registry()
    strategy_plan: dict[tuple[str, str, str], Any] = {}
    for ref in plan["strategies"]:
        key = (str(ref["pluginId"]), str(ref["strategyId"]), str(ref["pluginVersion"]))
        provider = providers.require_strategy(*key)
        _require_provider_identity(ref, provider)
        strategy_plan[key] = provider

    def apply(*, owner_id: Any, unit_id: Any, request_config: Mapping[str, Any]) -> tuple[Mapping[str, Any], dict[str, Any]]:
        if not isinstance(request_config, Mapping):
            raise TypeError("request_config must be an object")
        assignment = _assign(resolved, owner_id, unit_id, validated=True)
        return _apply_assignment(
            assignment, request_config,
            lambda r: strategy_plan[(str(r["pluginId"]), str(r["strategyId"]), str(r["pluginVersion"]))],
        )

    return apply


def compile_metric_extractor(
    spec: Mapping[str, Any], *, provider_registry: ExperimentRegistry | None = None,
) -> Callable[[Mapping[str, Any]], dict[str, float | bool | None]]:
    """Compile and pin a reusable metric extraction plan for one report scan."""
    plan_data = _rust_bridge.call(
        "exp_compile_metric_plan",
        {"spec": dict(spec) if isinstance(spec, Mapping) else spec},
    )
    providers = provider_registry or registry()
    plan: list[tuple[str, Any]] = []
    for entry in plan_data["metrics"]:
        ref = entry["reference"]
        provider = providers.require_metric(str(ref["pluginId"]), str(ref["metricId"]), str(ref["pluginVersion"]))
        _require_provider_identity(ref, provider)
        plan.append((entry["key"], provider))

    def extract(outcome: Mapping[str, Any]) -> dict[str, float | bool | None]:
        if not isinstance(outcome, Mapping):
            raise TypeError("experiment outcome must be an object")
        raw = {key: provider.extract(outcome) for key, provider in plan}
        return _rust_bridge.call("exp_validate_metric_values", {
            "values": _rust_bridge.sanitize_json(raw, nonjson_as_null=False),
        })

    return extract


def extract_metric_values(
    spec: Mapping[str, Any], outcome: Mapping[str, Any], *,
    provider_registry: ExperimentRegistry | None = None,
) -> dict[str, float | bool | None]:
    """Extract all resolved metrics from one outcome through plugin providers."""
    return compile_metric_extractor(spec, provider_registry=provider_registry)(outcome)


def analyze_experiment(
    spec: Mapping[str, Any], payload: Mapping[str, Any], *,
    provider_registry: ExperimentRegistry | None = None,
) -> dict[str, Any]:
    """Run the analyzer frozen into a spec after verifying its implementation."""
    if not isinstance(payload, Mapping):
        raise TypeError("experiment analyzer payload must be an object")
    resolved = validate_resolved_spec(spec)
    ref = resolved["analyzer"]
    provider = (provider_registry or registry()).require_analyzer(
        str(ref["pluginId"]), str(ref["analyzerId"]), str(ref["pluginVersion"]),
    )
    _require_provider_identity(ref, provider)
    result = provider.analyze({**copy.deepcopy(dict(payload)), "spec": resolved})
    if not isinstance(result, Mapping):
        raise ExperimentPluginError("experiment analyzer returned no object")
    return copy.deepcopy(dict(result))


__all__ = [
    "analyze_experiment", "apply_experiment", "assign_experiment",
    "compile_experiment_application", "compile_metric_extractor",
    "extract_metric_values",
]
