"""Backend-authored FieldSpec builders and OpenAPI schema projection (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call

VALID_PARAM_KINDS = frozenset({
    'text', 'textarea', 'select', 'list', 'int', 'bool',
})


def field_spec(key: str, kind: str, label: str, **metadata) -> dict:
    """Build one serializable FieldSpec for role/control schema tables."""
    return _rust_call('specs.field_spec', {
        'key': key, 'kind': kind, 'label': label, 'metadata': metadata,
    })


def field_spec_schema() -> dict:
    """Describe one backend-authored role/control editor field."""
    return _rust_call('specs.field_spec_schema', {})


def field_spec_list_schema() -> dict:
    return _rust_call('specs.field_spec_list_schema', {})


def field_spec_registry_schema(registry: dict) -> dict:
    """Describe one named registry of FieldSpec lists."""
    return _rust_call('specs.field_spec_registry_schema', {'names': list(registry)})


__all__ = [
    'VALID_PARAM_KINDS', 'field_spec', 'field_spec_schema',
    'field_spec_list_schema', 'field_spec_registry_schema',
]
