"""Scientific research-program contract normalization and readiness (Rust-backed).

All protocol, binding, tool-receipt, run-evidence, claim, manuscript, visual,
digest, and readiness computations execute in `tofu-research-cli`.
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib.research import _rust_bridge as _rb
from .decisions import (
    authoritative, has_unresolved_evidence, manuscript_audit,
    normalize_portfolio, receipt_outcome_consistent, research_decision,
)
from .history import MODULUS, normalize_history, observation_commitment, summary_for_program
from .observation_audit import (
    AUDIT_VERSION as OBSERVATION_AUDIT_VERSION,
    normalize_decision_rule, normalize_measurement_scope, normalize_observation_format,
)

PROGRAM_CONTRACT_VERSION = 'tofu.research-program/v1'
MAX_PROGRAM_BYTES = 640 * 1024
MAX_BINDINGS = 24
MAX_RUNS = 32
MAX_TOOL_RECEIPTS = 64
MAX_CLAIMS = 32
MAX_VISUALS = 24
MAX_TEXT = 12_000


def normalize_source_path(value: Any) -> str:
    """Return one safe relative manuscript path or ``''``."""
    return str(_rb.call('research_normalize_source_path', {'value': value}, sanitize=True))


def source_tree_digest(source_files: Any) -> str:
    """Hash canonical source paths and bytes for compile/publish receipts."""
    return str(_rb.call('research_source_tree_digest', {'source_files': source_files}, sanitize=True))


def _normalize_protocol(value: Any) -> dict[str, Any]:
    return _rb.call('research_normalize_protocol', {'value': value}, sanitize=True)


def _normalize_bindings(value: Any) -> list[dict[str, Any]]:
    return _rb.call('research_normalize_bindings', {'value': value}, sanitize=True)


def _normalize_tool_receipts(value: Any) -> list[dict[str, Any]]:
    return _rb.call('research_normalize_tool_receipts', {'value': value}, sanitize=True)


def normalize_run_evidence(value: Any) -> list[dict[str, Any]]:
    """Canonical bounded run collection; ambiguity never becomes partial evidence."""
    return _rb.call('research_normalize_run_evidence', {'value': value}, sanitize=True)


def run_result_identity(run: Mapping[str, Any]) -> str:
    """Canonical execution/evidence identity, excluding replay-time timestamps."""
    return str(_rb.call('research_run_result_identity', {'run': run}, sanitize=True))


def _normalize_claims(value: Any) -> list[dict[str, Any]]:
    return _rb.call('research_normalize_claims', {'value': value}, sanitize=True)


def _normalize_manuscript(value: Any) -> dict[str, str]:
    return _rb.call('research_normalize_manuscript', {'value': value}, sanitize=True)


def _normalize_source_files(value: Any) -> list[dict[str, Any]]:
    return _rb.call('research_normalize_source_files', {'value': value}, sanitize=True)


def _normalize_visuals(value: Any) -> list[dict[str, Any]]:
    return _rb.call('research_normalize_visuals', {'value': value}, sanitize=True)


def default_program_fields() -> dict[str, Any]:
    """Return detached defaults for every research-program field."""
    return _rb.call('research_default_program_fields')


def hypothesis_identity_payload(program: Mapping[str, Any]):
    """Preserve legacy text identity; bound selections include original source."""
    return _rb.call('research_hypothesis_identity_payload', {'program': program}, sanitize=True)


def dependency_digests(program: Mapping[str, Any]) -> dict[str, str]:
    """Canonical dependency identities; missing old snapshots stay unverified."""
    return _rb.call('research_dependency_digests', {'program': program}, sanitize=True)


def claim_evidence_digest(claim: Mapping[str, Any], runs: list[dict]) -> str:
    return str(_rb.call(
        'research_claim_evidence_digest',
        {'claim': claim, 'runs': list(runs)},
        sanitize=True,
    ))


def _validated_evidence(raw: Mapping[str, Any]) -> tuple[list[dict], list[dict]]:
    runs, claims = _rb.call('research_validated_evidence', {'raw': raw}, sanitize=True)
    return runs, claims


def scientific_dependency_digest(program: Mapping[str, Any]) -> str:
    """Identify normalized science reviewed when a manuscript was generated."""
    return str(_rb.call('research_scientific_dependency_digest', {'program': program}, sanitize=True))


def normalized_compiled_build(value: Any) -> dict | None:
    """Normalize a server-written build reference, never a compiler assertion."""
    return _rb.call('research_normalized_compiled_build', {'value': value}, sanitize=True)


def compilation_current(compilation: Mapping, source_digest: str) -> bool:
    return bool(_rb.call(
        'research_compilation_current',
        {'compilation': compilation, 'source_digest': source_digest},
        sanitize=True,
    ))


def normalize_program_fields(raw: Mapping[str, Any] | None) -> dict[str, Any]:
    """Normalize the program-owned portion of a persisted workspace."""
    from . import science_reduction
    if science_reduction.verify_observations is not science_reduction._DEFAULT_VERIFY_OBSERVATIONS:
        traced = _rb.call(
            'research_normalize_program_fields',
            {'raw': raw, 'trace_verify_calls': True},
            sanitize=True,
        )
        for payload, protocol in traced.get('verify_calls') or ():
            science_reduction.verify_observations(payload, protocol)
        return traced['result']
    return _rb.call('research_normalize_program_fields', {'raw': raw}, sanitize=True)


def readiness(program: Mapping[str, Any]) -> dict[str, Any]:
    """Derive submission gates from evidence; never persist a percentage."""
    return _rb.call('research_readiness', {'program': program}, sanitize=True)


def encoded_program_size(program: Mapping[str, Any]) -> int:
    return int(_rb.call('research_encoded_program_size', {'program': program}, sanitize=True))


__all__ = [
    'MAX_BINDINGS', 'MAX_CLAIMS', 'MAX_PROGRAM_BYTES', 'MAX_RUNS',
    'MAX_VISUALS', 'OBSERVATION_AUDIT_VERSION', 'PROGRAM_CONTRACT_VERSION',
    'MODULUS', 'authoritative', 'claim_evidence_digest', 'compilation_current',
    'default_program_fields', 'dependency_digests', 'encoded_program_size',
    'has_unresolved_evidence', 'hypothesis_identity_payload', 'manuscript_audit',
    'normalize_decision_rule', 'normalize_history', 'normalize_measurement_scope',
    'normalize_observation_format', 'normalize_portfolio', 'normalize_program_fields',
    'normalize_run_evidence', 'normalize_source_path', 'normalized_compiled_build',
    'observation_commitment', 'readiness', 'receipt_outcome_consistent',
    'research_decision', 'run_result_identity', 'scientific_dependency_digest',
    'source_tree_digest', 'summary_for_program',
]
