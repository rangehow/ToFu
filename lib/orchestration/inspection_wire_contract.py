"""Detached inspection response projection shared by all HTTP adapters (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call


def inspection_contract() -> dict:
    return _rust_call('contracts.inspection_contract', {})


def inspection_response_schema() -> dict:
    return _rust_call('contracts.inspection_response_schema', {})


def inspection_contract_schema() -> dict:
    return _rust_call('contracts.inspection_contract_schema', {})


def inspection_response_fields(
    inspection: dict,
    *,
    include_errors: bool = False,
) -> dict:
    return _rust_call('contracts.inspection_response_fields', {
        'inspection': inspection, 'include_errors': include_errors,
    })


__all__ = [
    'inspection_contract', 'inspection_response_schema',
    'inspection_contract_schema', 'inspection_response_fields',
]
