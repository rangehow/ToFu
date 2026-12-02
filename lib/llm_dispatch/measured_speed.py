"""Route-measured output speed as fast-tier evidence (Rust-backed)."""

from __future__ import annotations

from collections.abc import Iterable, Mapping

from lib.llm_dispatch import _rust_bridge as _bridge


def measured_speed_evidence(slots: Iterable) -> Mapping[str, object]:
    """``{logical Model: RoutingSpeed}`` from the measured throughput of *slots*."""
    from lib.model_catalog.aa import RoutingSpeed

    samples = []
    for slot in slots:
        throughput = float(getattr(slot, 'throughput_ema', 0.0) or 0.0)
        if throughput > 0:
            identity = getattr(slot, 'logical_model', '') or slot.model
            samples.append([str(identity), throughput])
    if not samples:
        return {}
    verdicts = _bridge.call('measured_speed_evidence', {'samples': samples})
    return {
        model: RoutingSpeed(
            output_tokens_per_second=float(row['output_tokens_per_second']),
            intelligence=None,
            fast=bool(row['fast']),
        )
        for model, row in verdicts.items()
    }


__all__ = ['measured_speed_evidence']
