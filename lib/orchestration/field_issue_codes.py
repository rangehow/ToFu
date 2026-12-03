"""Canonical diagnostic codes for backend and Studio FieldSpec validation (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call

FIELD_UNKNOWN = 'field.unknown'
FIELD_TYPE_LIST, FIELD_MAX_ITEMS, FIELD_MAX_ITEM_LENGTH = 'field.type.list', 'field.max_items', 'field.max_item_length'
FIELD_TYPE_BOOLEAN, FIELD_TYPE_INTEGER = 'field.type.boolean', 'field.type.integer'
FIELD_MINIMUM, FIELD_MAXIMUM, FIELD_RUNTIME_MAX = 'field.minimum', 'field.maximum', 'field.runtime_max'
FIELD_CHOICE, FIELD_TYPE_STRING, FIELD_MAX_LENGTH = 'field.choice', 'field.type.string', 'field.max_length'
FIELD_CONTRACT_UNSUPPORTED = 'field.contract.unsupported'

def field_client_failure_codes() -> dict[str, str]: return _rust_call('specs.field_client_failure_codes', {})

__all__ = [
    'FIELD_CHOICE', 'FIELD_CONTRACT_UNSUPPORTED', 'FIELD_MAXIMUM', 'FIELD_MAX_ITEMS',
    'FIELD_MAX_ITEM_LENGTH', 'FIELD_MAX_LENGTH', 'FIELD_MINIMUM', 'FIELD_RUNTIME_MAX',
    'FIELD_TYPE_BOOLEAN', 'FIELD_TYPE_INTEGER', 'FIELD_TYPE_LIST', 'FIELD_TYPE_STRING',
    'FIELD_UNKNOWN', 'field_client_failure_codes',
]
