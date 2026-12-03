"""Fixed request-local strategies for long-agent single-factor experiments."""

from __future__ import annotations

from collections.abc import Mapping
from pathlib import Path
from typing import Any

from lib.error_envelope import _rust_bridge

from .registry import StrategyProvider, implementation_digest

_DEFS: dict[str, Any] = _rust_bridge.call("exp_builtin_defs")["longAgent"]
CONTROL_POLICY: dict[str, Any] = _DEFS["controlPolicy"]
LONG_AGENT_POLICIES: dict[str, dict[str, Any]] = _DEFS["policies"]
_IMPLEMENTATION_DIGEST = implementation_digest(Path(__file__))


def _resolve(strategy_id: str):
    return lambda raw: _rust_bridge.call(
        "exp_long_agent_strategy_op", {"action": "resolve", "strategy_id": strategy_id, "raw": dict(raw)},
    )


def _conflict(config: Mapping[str, Any]) -> str | None:
    return _rust_bridge.call(
        "exp_long_agent_strategy_op", {"action": "conflict", "config": config}, sanitize=True,
    )


def _apply(config: Mapping[str, Any], policy: Mapping[str, Any]) -> dict[str, Any]:
    return _rust_bridge.call(
        "exp_long_agent_strategy_op", {"action": "apply", "config": dict(config), "policy": dict(policy)},
    )


def strategy_providers(plugin_id: str, version: str) -> tuple[StrategyProvider, ...]:
    schema = _DEFS["strategySchema"]
    return tuple(
        StrategyProvider(
            plugin_id, strategy_id, version, _IMPLEMENTATION_DIGEST,
            f"Fixed long-agent strategy: {strategy_id}", schema,
            _resolve(strategy_id), _conflict, _apply,
        )
        for strategy_id in LONG_AGENT_POLICIES
    )


__all__ = ["CONTROL_POLICY", "LONG_AGENT_POLICIES", "strategy_providers"]
