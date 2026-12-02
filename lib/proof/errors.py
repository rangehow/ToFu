"""Typed proof-domain failures and Rust bridge error translator."""

from __future__ import annotations

from lib.server_boot._tail_bridge import call as _tail_call


class ProofError(Exception):
    """Raised when a proof bundle or an assembly input is invalid."""

    def __init__(self, code: str, message: str):
        super().__init__(message)
        self.code = code
        self.message = message


def _call_proof(op: str, payload: dict):
    try:
        return _tail_call(op, payload, sanitize=True, strict=False)
    except RuntimeError as exc:
        if getattr(exc, 'error_type', None) == 'ProofError':
            raise ProofError(exc.extra.get('code', 'proof_contract'), exc.message) from None
        raise
