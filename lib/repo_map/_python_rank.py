"""Rust-backed weighted CSR PageRank kernel (`rm_pagerank_solve`)."""
from __future__ import annotations

from lib.error_envelope._rust_bridge import call as _call

DAMPING = 0.85


def solve(offsets, targets, weights, personal, *, tolerance=1e-6, maximum_iterations=100):
    return _call('rm_pagerank_solve', {'offsets': list(offsets), 'targets': list(targets), 'weights': list(weights),
                 'personal': list(personal), 'tolerance': tolerance, 'maximum_iterations': maximum_iterations})
