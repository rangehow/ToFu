"""JSON Schema projections for stored-definition wire contracts (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._control_specs import CONTROL_KINDS as CONTROL_KINDS
from lib.orchestration._rust_bridge import call as _rust_call


def definition_request_schema() -> dict:
    return _rust_call('contracts.definition_request_schema', {})


def definition_layout_schema() -> dict:
    return _rust_call('contracts.definition_layout_schema', {})


def definition_candidate_schema() -> dict:
    return _rust_call('contracts.definition_candidate_schema', {})


def definition_list_contract_schema() -> dict:
    return _rust_call('contracts.definition_list_contract_schema', {})


def definition_entry_contract_schema() -> dict:
    return _rust_call('contracts.definition_entry_contract_schema', {})


def definition_write_contract_schema() -> dict:
    return _rust_call('contracts.definition_write_contract_schema', {})


def definition_list_response_schema() -> dict:
    return _rust_call('contracts.definition_list_response_schema', {})


def definition_entry_response_schema(*, written: bool = False) -> dict:
    return _rust_call('contracts.definition_entry_response_schema', {'written': written})


def definition_delete_response_schema() -> dict:
    return _rust_call('contracts.definition_delete_response_schema', {})


__all__ = [
    'definition_candidate_schema', 'definition_delete_response_schema',
    'definition_entry_contract_schema', 'definition_entry_response_schema',
    'definition_layout_schema', 'definition_list_contract_schema',
    'definition_list_response_schema', 'definition_request_schema',
    'definition_write_contract_schema',
]
