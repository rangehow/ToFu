"""Advance an opted-in Codex account's history and exact wire grants under CAS.

Single-path pure-Rust authority via ``packages/tofu-oauth``.
"""
from lib.oauth._rust_bridge import call as _rust_call


def has_complete_codex_history(document, fingerprint):
    return bool(_rust_call('has_complete_codex_history', {
        'document': document,
        'fingerprint': str(fingerprint or ''),
    }))


def apply_codex_history(previous, candidate, evidence):
    """Update the caller-owned admitted CAS candidate; never widen unscoped grants."""
    from lib.model_catalog._creator_identity import creator_family, strip_routing_decoration

    wires = sorted(evidence.wires)
    wire_pending_eligible = {
        wire: (creator_family(wire) == 'openai' and strip_routing_decoration(wire) == wire)
        for wire in wires
    }
    updated = _rust_call('apply_codex_history', {
        'previous': previous,
        'candidate': candidate,
        'account_fingerprint': str(evidence.account_fingerprint or ''),
        'wires': wires,
        'visible_wires': sorted(evidence.visible_wires),
        'wire_pending_eligible': wire_pending_eligible,
    })
    candidate.clear()
    candidate.update(updated)
