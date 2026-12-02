"""Canonical FieldSpec values for saved orchestration definitions (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._control_specs import control_param_schema as _control_param_schema
from lib.orchestration._rust_bridge import call as _rust_call


def field_value_contract() -> dict:
    """Describe canonical FieldSpec values at definition write boundaries."""
    return _rust_call('specs.field_value_contract', {})


def field_value_contract_schema() -> dict:
    """Describe the canonical persisted FieldSpec value policy."""
    return _rust_call('specs.field_value_contract_schema', {})


def canonicalize_field_params(schema: list[dict], params: dict) -> dict:
    """Return detached params with known FieldSpec values canonicalized."""
    if not isinstance(params, dict):
        return {}
    return _rust_call('specs.canonicalize_field_params', {
        'schema': schema, 'params': params,
    })


def canonicalize_definition_field_values(definition: dict) -> dict:
    """Return a detached definition with canonical known parameter values."""
    if not isinstance(definition, dict):
        return {}
    return _rust_call('specs.canonicalize_definition_field_values', {
        'definition': definition,
    })


__all__ = [
    'field_value_contract', 'field_value_contract_schema',
    'canonicalize_field_params', 'canonicalize_definition_field_values',
]
