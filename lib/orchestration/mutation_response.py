"""HTTP projection for canonical orchestration mutation results (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.mutation_result import OrchestrationMutationResult


def mutation_reason_http_status(reason: str) -> int:
    return _rust_call('lifecycle.mutation_reason_http_status', {'reason': reason})


def mutation_http_status(result: OrchestrationMutationResult) -> int:
    return 200 if result.ok else mutation_reason_http_status(
        result.canonical_reason)


def mutation_error_message(result: OrchestrationMutationResult) -> str:
    return _rust_call('lifecycle.mutation_error_message', {
        'mutation': result._wire(),
    })


def mutation_response(
    result: OrchestrationMutationResult,
) -> tuple[dict, int]:
    """Project the canonical mutation result and HTTP status."""
    res = _rust_call('lifecycle.mutation_response', {'mutation': result._wire()})
    return res['payload'], int(res['status'])


__all__ = [
    'mutation_error_message', 'mutation_http_status',
    'mutation_reason_http_status', 'mutation_response',
]
