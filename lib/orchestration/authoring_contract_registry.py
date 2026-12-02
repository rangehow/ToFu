"""Canonical section registry shared by authoring values and OpenAPI (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call

_REG = _rust_call('contracts.contract_section_registry', {})
AUTHORING_OBJECT_SECTION_NAMES = tuple(_REG['authoring'])
RUNTIME_CONTRACT_SECTION_NAMES = tuple(_REG['runtime'])


def rolling_optional_section_fields() -> dict[str, list[str]]:
    return _rust_call('contracts.rolling_optional_section_fields', {})


def contract_section_registry() -> dict[str, object]:
    return _rust_call('contracts.contract_section_registry', {})


def contract_section_registry_schema() -> dict:
    return _rust_call('contracts.contract_section_registry_schema', {})


__all__ = [
    'AUTHORING_OBJECT_SECTION_NAMES', 'RUNTIME_CONTRACT_SECTION_NAMES',
    'contract_section_registry', 'contract_section_registry_schema',
    'rolling_optional_section_fields',
]
