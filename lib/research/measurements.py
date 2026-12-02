"""Construct reported paired observations from measured samples (Rust-backed).

Entry: build_paired_observation. Delegates alignment, paired statistics,
schema checks, and protocol verification to `tofu-research-cli`.
"""
from __future__ import annotations

from lib.research import _rust_bridge as _rb
from .observation_audit import observation_contract


def build_paired_observation(protocol, *, comparison, partitions, method_samples, baseline_samples):
    """Align {seed,value} records to frozen seeds and produce the exact contract."""
    payload = _rb.call(
        'research_build_paired_observation',
        {
            'protocol': protocol,
            'comparison': comparison,
            'partitions': partitions,
            'method_samples': method_samples,
            'baseline_samples': baseline_samples,
        },
        sanitize=True,
    )
    import jsonschema
    try:
        jsonschema.validate(payload['scientific_observations'], observation_contract(protocol))
    except jsonschema.ValidationError as exc:
        raise ValueError('measured observation violates its schema') from exc
    return payload
