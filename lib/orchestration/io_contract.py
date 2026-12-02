"""Backend-owned Typed-I/O constants and authoring contract projection (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call

IO_TYPE_ORDER = ('text', 'json', 'artifact', 'file', 'number', 'bool', 'any')
VALID_IO_TYPES = frozenset(IO_TYPE_ORDER)
MAX_IO_PORTS = 12
IO_PORT_NAME_CONTRACT = {'required': True, 'uniqueWithinSide': True}
DEFAULT_OUTPUT_NAME = 'text'
IO_START_REF = 'start'
IO_AUTHORING_PRESETS = _rust_call('io.contract_schema', {})['presets']


def io_contract_schema() -> dict:
    """Return a detached, serializable Typed-I/O authoring contract."""
    return _rust_call('io.contract_schema', {})


def io_contract_document_schema() -> dict:
    """Describe the serializable Typed-I/O contract metadata."""
    return _rust_call('io.contract_document_schema', {})


__all__ = [
    'IO_TYPE_ORDER', 'VALID_IO_TYPES', 'MAX_IO_PORTS',
    'IO_PORT_NAME_CONTRACT', 'DEFAULT_OUTPUT_NAME', 'IO_START_REF',
    'IO_AUTHORING_PRESETS', 'io_contract_schema',
    'io_contract_document_schema',
]
