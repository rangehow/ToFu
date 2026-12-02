"""Endpoint-specific outcome policy for canonical mutation results (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call


def mutation_endpoint_contract(endpoint: str) -> dict:
    return _rust_call('lifecycle.mutation_endpoint_contract', {'endpoint': endpoint})


def mutation_endpoint_contracts() -> dict[str, dict]:
    return _rust_call('lifecycle.mutation_endpoint_contracts', {})


__all__ = ['mutation_endpoint_contract', 'mutation_endpoint_contracts']
