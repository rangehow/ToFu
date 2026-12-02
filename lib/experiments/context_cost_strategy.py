"""Context-cost request strategies and their independently pinned digest."""

from __future__ import annotations

from collections.abc import Mapping
from pathlib import Path
from typing import Any

from lib.error_envelope import _rust_bridge

from .registry import StrategyProvider, implementation_digest

_DEFS: dict[str, Any] = _rust_bridge.call("exp_builtin_defs")["contextCost"]
CONTROL_POLICY: dict[str, Any] = _DEFS["controlPolicy"]
OPTIMIZED_POLICY: dict[str, Any] = _DEFS["optimizedPolicy"]
_IMPLEMENTATION_DIGEST = implementation_digest(Path(__file__))


def _resolve(strategy_id: str):
    return lambda raw: _rust_bridge.call(
        "exp_context_cost_strategy_op", {"action": "resolve", "strategy_id": strategy_id, "raw": dict(raw)},
    )


def _conflict(config: Mapping[str, Any]) -> str | None:
    return _rust_bridge.call(
        "exp_context_cost_strategy_op", {"action": "conflict", "config": config}, sanitize=True,
    )


def _apply(config: Mapping[str, Any], policy: Mapping[str, Any]) -> dict[str, Any]:
    return _rust_bridge.call(
        "exp_context_cost_strategy_op", {"action": "apply", "config": dict(config), "policy": dict(policy)},
    )


def strategy_providers(plugin_id: str, version: str) -> tuple[StrategyProvider, ...]:
    """Build the two fixed strategy providers for one plugin version."""
    schema = _DEFS["strategySchema"]
    return tuple(
        StrategyProvider(
            plugin_id, item["id"], version, _IMPLEMENTATION_DIGEST,
            item["description"], schema, _resolve(item["id"]), _conflict, _apply,
        )
        for item in _DEFS["strategies"]
    )


__all__ = ["CONTROL_POLICY", "OPTIMIZED_POLICY", "strategy_providers"]
