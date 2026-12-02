"""Published policy metadata and OpenAPI schemas for mutations (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call


def mutation_contract() -> dict:
    return _rust_call('lifecycle.mutation_contract', {})


def mutation_contract_schema() -> dict:
    return _rust_call('lifecycle.mutation_contract_schema', {})


def mutation_payload_schema(
    action: str | None = None,
    reasons: list[str] | None = None,
) -> dict:
    return _rust_call('lifecycle.mutation_payload_schema', {
        'action': action, 'reasons': list(reasons) if reasons else None,
    })


def mutation_response_schema(action: str, reasons: list[str]) -> dict:
    return _rust_call('lifecycle.mutation_response_schema', {
        'action': action, 'reasons': list(reasons),
    })


__all__ = [
    'mutation_contract', 'mutation_contract_schema',
    'mutation_payload_schema', 'mutation_response_schema',
]
