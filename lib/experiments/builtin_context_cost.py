"""Built-in context-cost strategy, metric, and analyzer plugin."""

from __future__ import annotations

from pathlib import Path
from typing import Any

from lib.error_envelope import _rust_bridge

from .context_cost_metrics import metric_providers
from .context_cost_strategy import CONTROL_POLICY, OPTIMIZED_POLICY, strategy_providers
from .decision import analyze_context_cost
from .registry import AnalyzerProvider, ExperimentPlugin, implementation_digest

_DEFS: dict[str, Any] = _rust_bridge.call("exp_builtin_defs")["contextCost"]
PLUGIN_ID: str = _DEFS["pluginId"]
PLUGIN_VERSION: str = _DEFS["pluginVersion"]
_ANALYZER_DIGEST = implementation_digest(Path(__file__).with_name("decision.py"))


def plugin() -> ExperimentPlugin:
    """Return the immutable built-in capability bundle."""
    a = _DEFS["analyzer"]
    return ExperimentPlugin(
        plugin_id=PLUGIN_ID, version=PLUGIN_VERSION, description=_DEFS["description"],
        strategies=strategy_providers(PLUGIN_ID, PLUGIN_VERSION),
        metrics=metric_providers(PLUGIN_ID, PLUGIN_VERSION),
        analyzers=(AnalyzerProvider(
            PLUGIN_ID, a["id"], PLUGIN_VERSION, _ANALYZER_DIGEST,
            a["description"], analyze_context_cost,
        ),),
    )


def context_cost_spec(
    *, experiment_id: str, traffic_percent: int,
    treatment_percent: int, minimum_sample_size: int,
) -> dict[str, Any]:
    """Resolve the maintained two-arm specification through the registry."""
    from .contracts import resolve_experiment_spec

    return resolve_experiment_spec(_rust_bridge.call("exp_build_context_cost_raw_spec", {
        "experiment_id": experiment_id, "traffic_percent": int(traffic_percent),
        "treatment_percent": int(treatment_percent), "minimum_sample_size": int(minimum_sample_size),
    }))


__all__ = [
    "CONTROL_POLICY", "OPTIMIZED_POLICY", "PLUGIN_ID",
    "PLUGIN_VERSION", "context_cost_spec", "plugin",
]
