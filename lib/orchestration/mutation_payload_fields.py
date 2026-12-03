"""Canonical field registry for versioned orchestration mutation payloads (Rust-backed)."""

from __future__ import annotations

from typing import Final

from lib.orchestration._rust_bridge import call as _rust_call

_TABLE = _rust_call('service.mutation_payload_fields', {})
MUTATION_PAYLOAD_FIELD_SPECS: Final = tuple(tuple(row) for row in _TABLE['specs'])


def mutation_payload_field_contract() -> dict[str, dict[str, str]]:
    return _rust_call('service.mutation_payload_fields', {})['contract']


def mutation_payload_field_names() -> dict[str, str]:
    return _rust_call('service.mutation_payload_fields', {})['names']


__all__ = [
    'MUTATION_PAYLOAD_FIELD_SPECS', 'mutation_payload_field_contract',
    'mutation_payload_field_names',
]
