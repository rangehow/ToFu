"""Deterministic consistency checks over reported scientific observations (Rust-backed).

Entry point: verify_observations. All numeric verification, Shewchuk paired
statistics, partition checks, strict duplicate-key JSON decoding, and schema
contract assembly execute in the pure-Rust `tofu-research-cli` engine.
"""
from __future__ import annotations

from functools import lru_cache
import json
from pathlib import Path

from lib.research import _rust_bridge as _rb

AUDIT_VERSION = 7
FORMAT = 'tofu.scientific-observations/v1'
IDENTIFIED_FORMAT = 'tofu.scientific-observations/v2'
CHECKS = ('baseline_fairness', 'uncertainty', 'seeds', 'validation_split')


def normalize_observation_format(value):
    return _rb.call('research_normalize_observation_format', {'value': value}, sanitize=True)


def normalize_decision_rule(rule):
    """Validate an explicit owner-frozen rule; never guess metric direction."""
    return _rb.call('research_normalize_decision_rule', {'rule': rule}, sanitize=True)


def normalize_measurement_scope(scope):
    """Freeze exact measurement identities and budget, without inventing evidence."""
    return _rb.call('research_normalize_measurement_scope', {'scope': scope}, sanitize=True)


def measured_outcome(mean, standard_error, rule):
    """Apply a frozen SE margin, not a confidence interval/significance test."""
    return _rb.call(
        'research_measured_outcome',
        {'mean': mean, 'standard_error': standard_error, 'rule': rule},
        sanitize=True,
    )


def partition_digest(partitions):
    return _rb.call('research_partition_digest', {'partitions': partitions}, sanitize=True)


def _partition_valid(partitions):
    return bool(_rb.call('research_partition_valid', {'partitions': partitions}, sanitize=True))


def paired_statistics(method_values, baseline_values):
    """Compute aligned paired mean/SE; caller retains seed identity authority."""
    if not isinstance(method_values, list) or not isinstance(baseline_values, list):
        raise ValueError('paired statistics require equally sized finite sample lists')
    mean, se = _rb.call(
        'research_paired_statistics',
        {'method_values': method_values, 'baseline_values': baseline_values},
        sanitize=True,
    )
    return float(mean), float(se)


def verify_observations(payload, protocol):
    """Never promote a claimed ``verified`` flag without computable evidence."""
    return _rb.call(
        'research_verify_observations',
        {'payload': payload, 'protocol': protocol},
        sanitize=True,
    )


@lru_cache(maxsize=1)
def _observation_schema():
    """One process-lifetime canonical schema; callers receive copies, never this template."""
    authority = Path(__file__).resolve().parents[2] / 'contracts/research_program_v1.schema.json'
    return json.loads(authority.read_text(encoding='utf-8'))['$defs']['scientificObservations']


def observation_contract(protocol=None):
    """Return the retained machine-readable input contract for agent/tool authors."""
    return _rb.call(
        'research_observation_contract',
        {'base_schema': _observation_schema(), 'protocol': protocol},
        sanitize=True,
    )


def decision_rule_contract():
    """Expose the canonical numeric proposal contract without executing a model."""
    authority = Path(__file__).resolve().parents[2] / 'contracts/research_program_v1.schema.json'
    return json.loads(authority.read_text(encoding='utf-8'))['$defs']['scientificDecisionRule']


def decode_observation_json(text):
    """Decode unambiguous scientific originals; duplicate keys never select a verdict."""
    if not isinstance(text, str):
        raise TypeError('observation JSON input must be a string')
    return _rb.call('research_decode_observation_json', {'text': text})
