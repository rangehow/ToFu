"""Canonical runtime projection of ``tofu.experiment/v1`` specifications."""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib.error_envelope import _rust_bridge

CONTRACT_VERSION = "tofu.experiment/v1"
ASSIGNMENT_ALGORITHM = "sha256-owner-unit-v1"


class ExperimentContractError(ValueError):
    """Raised when an experiment cannot be resolved without ambiguity."""


_rust_bridge.register_error_type(
    "ExperimentContractError", lambda _resp, msg: ExperimentContractError(msg),
)


def _call_contract(op: str, payload: dict[str, Any]) -> Any:
    try:
        return _rust_bridge.call(op, payload)
    except ExperimentContractError:
        raise
    except (TypeError, ValueError, UnicodeEncodeError) as exc:
        raise ExperimentContractError("experiment values must be finite JSON") from exc


def canonical_json(value: Any) -> str:
    """Serialize a JSON value deterministically for durable fingerprints."""
    return str(_call_contract("exp_canonical_json", {"value": value}))


def document_digest(value: Any) -> str:
    """Return the SHA-256 digest of one canonical JSON document."""
    return str(_call_contract("exp_document_digest", {"value": value}))


def resolve_experiment_spec(
    raw: Mapping[str, Any], *, provider_registry: Any | None = None,
) -> dict[str, Any]:
    """Resolve provider configs and return one immutable experiment document."""
    prepared = _call_contract(
        "exp_prepare_spec_resolution",
        {"raw": dict(raw) if isinstance(raw, Mapping) else raw},
    )
    if provider_registry is None:
        from .registry import registry

        provider_registry = registry(discover=False)
    resolved_arms = []
    for arm in prepared["arms"]:
        provider = provider_registry.require_strategy(
            arm["pluginId"], arm["strategyId"], arm["pluginVersion"],
        )
        resolved_arms.append({
            "id": arm["id"], "allocationBps": arm["allocationBps"],
            "strategy": {
                "pluginId": provider.plugin_id, "strategyId": provider.strategy_id,
                "pluginVersion": provider.version,
                "implementationDigest": provider.implementation_digest,
                "config": provider.resolve_config(arm["config"]),
            },
        })
    resolved_metrics = []
    for item in prepared["metrics"]:
        metric = provider_registry.require_metric(
            item["pluginId"], item["metricId"], item["pluginVersion"],
        )
        resolved_metrics.append({
            "pluginId": item["pluginId"], "metricId": item["metricId"],
            "pluginVersion": metric.version,
            "implementationDigest": metric.implementation_digest,
            "unit": metric.unit, "direction": metric.direction,
        })
    aref = prepared["analyzer"]
    analyzer = provider_registry.require_analyzer(
        aref["pluginId"], aref["analyzerId"], aref["pluginVersion"],
    )
    return _call_contract("exp_finalize_spec_resolution", {
        "prepared": prepared, "resolvedArms": resolved_arms,
        "resolvedMetrics": resolved_metrics,
        "resolvedAnalyzer": {
            "pluginId": analyzer.plugin_id, "analyzerId": analyzer.analyzer_id,
            "pluginVersion": analyzer.version,
            "implementationDigest": analyzer.implementation_digest,
        },
    })


def validate_resolved_spec(
    raw: Mapping[str, Any], *, expected_digest: str | None = None,
) -> dict[str, Any]:
    """Verify a resolved specification without consulting installed plugins."""
    return _call_contract("exp_validate_resolved_spec", {
        "raw": dict(raw) if isinstance(raw, Mapping) else raw,
        "expected_digest": expected_digest,
    })


__all__ = [
    "ASSIGNMENT_ALGORITHM", "CONTRACT_VERSION", "ExperimentContractError",
    "canonical_json", "document_digest", "resolve_experiment_spec",
    "validate_resolved_spec",
]
