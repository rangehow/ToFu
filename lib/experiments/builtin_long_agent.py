"""Built-in long-agent experiment strategies and maintained pilot spec."""

from __future__ import annotations

from typing import Any

from lib.error_envelope import _rust_bridge

from .long_agent_strategy import strategy_providers
from .registry import ExperimentPlugin

_DEFS: dict[str, Any] = _rust_bridge.call("exp_builtin_defs")["longAgent"]
PLUGIN_ID: str = _DEFS["pluginId"]
PLUGIN_VERSION: str = _DEFS["pluginVersion"]
COMBINED_REQUIRED_WINNERS = frozenset(_DEFS["combinedRequiredWinners"])
PROMPT_ABLATION_STRATEGIES = frozenset(_DEFS["promptAblationStrategies"])


def plugin() -> ExperimentPlugin:
    return ExperimentPlugin(
        plugin_id=PLUGIN_ID, version=PLUGIN_VERSION, description=_DEFS["description"],
        strategies=strategy_providers(PLUGIN_ID, PLUGIN_VERSION),
    )


def long_agent_spec(
    *, experiment_id: str, candidate_strategy: str,
    enrollment_percent: int = 10, minimum_sample_size: int = 20,
    independently_winning: set[str] | None = None,
) -> dict[str, Any]:
    """Build one pre-registered 50/50 single-factor pilot."""
    from .contracts import resolve_experiment_spec

    return resolve_experiment_spec(_rust_bridge.call("exp_build_long_agent_raw_spec", {
        "experiment_id": experiment_id, "candidate_strategy": candidate_strategy,
        "enrollment_percent": int(enrollment_percent), "minimum_sample_size": int(minimum_sample_size),
        "independently_winning": list(independently_winning) if independently_winning is not None else None,
    }))


__all__ = [
    "COMBINED_REQUIRED_WINNERS", "PLUGIN_ID", "PLUGIN_VERSION",
    "PROMPT_ABLATION_STRATEGIES", "long_agent_spec", "plugin",
]
