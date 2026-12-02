"""Proof bundle verification core (Rust-backed)."""

from __future__ import annotations

from lib.server_boot._tail_bridge import call as _tail_call

VERDICT_VALID = 'valid'
VERDICT_PARTIAL = 'partial'
VERDICT_TAMPERED = 'tampered'
VERDICT_UNKNOWN_EVIDENCE = 'unknown_evidence'


def verify_proof_bundle(bundle, *, resolver=None) -> dict:
    """Verify one submitted bundle structurally and optionally against live authorities."""
    res = _tail_call(
        'proof.verify_structural',
        {'bundle': bundle, 'has_resolver': resolver is not None},
        sanitize=True,
        strict=False,
    )
    if res['done']:
        return res['result']
    recomputed = [resolver(item) for item in bundle['evidence']]
    return _tail_call(
        'proof.verify_finalize',
        {'bundle': bundle, 'recomputed_digests': recomputed},
        sanitize=True,
        strict=False,
    )
