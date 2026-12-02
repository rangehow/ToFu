"""lib/proof/ — Proof-carrying deliverables: verifiable evidence bundles (Rust-backed)."""

from .assemble import assemble_task_proof
from .errors import ProofError
from .verify import verify_proof_bundle

__all__ = ['assemble_task_proof', 'verify_proof_bundle', 'ProofError']
