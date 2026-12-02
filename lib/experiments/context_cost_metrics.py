"""Context-cost outcome metrics and their independently pinned digest."""

from __future__ import annotations

from collections.abc import Mapping
from pathlib import Path
from typing import Any

from lib.error_envelope import _rust_bridge

from .registry import MetricProvider, implementation_digest

_METRICS: list[dict[str, str]] = _rust_bridge.call("exp_builtin_defs")["contextCost"]["metrics"]
_IMPLEMENTATION_DIGEST = implementation_digest(Path(__file__))


def _extract(metric_id: str):
    return lambda outcome: _rust_bridge.call(
        "exp_context_cost_extract_metric", {"metric_id": metric_id, "outcome": outcome}, sanitize=True,
    )


def metric_providers(plugin_id: str, version: str) -> tuple[MetricProvider, ...]:
    """Build the outcome metric providers for one plugin version."""
    return tuple(
        MetricProvider(
            plugin_id, m["id"], version, _IMPLEMENTATION_DIGEST,
            m["description"], m["unit"], m["direction"], _extract(m["id"]),
        )
        for m in _METRICS
    )


__all__ = ["metric_providers"]
