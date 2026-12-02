"""Deterministic cluster-level inference for the built-in cost experiment."""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from typing import Any

from lib.error_envelope import _rust_bridge


def bootstrap_mean_difference(
    control: Sequence[float], candidate: Sequence[float], *,
    confidence: float, seed: str, iterations: int = 2_000,
) -> dict[str, Any] | None:
    """Return a deterministic assignment-unit bootstrap for candidate-control."""
    return _rust_bridge.call("exp_bootstrap_mean_difference", {
        "control": control, "candidate": candidate,
        "confidence": confidence, "seed": seed, "iterations": iterations,
    }, sanitize=True)


def sample_ratio_mismatch(
    observed: Mapping[str, int], expected_bps: Mapping[str, int], *, alpha: float,
) -> dict[str, Any]:
    """Return the chi-square SRM diagnostic for one multinomial allocation."""
    return _rust_bridge.call("exp_sample_ratio_mismatch", {
        "observed": observed, "expected_bps": expected_bps, "alpha": alpha,
    }, sanitize=True)


def analyze_context_cost(payload: Mapping[str, Any]) -> dict[str, Any]:
    """Analyze the two-arm context-cost experiment without silent fallbacks."""
    return _rust_bridge.call(
        "exp_analyze_context_cost", {"payload": payload}, sanitize=True,
    )


__all__ = [
    "analyze_context_cost", "bootstrap_mean_difference", "sample_ratio_mismatch",
]
