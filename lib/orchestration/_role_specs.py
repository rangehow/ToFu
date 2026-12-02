"""Backend-owned role FieldSpecs, bounds and field validation (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.field_spec_contract import (
    VALID_PARAM_KINDS as VALID_PARAM_KINDS,
    field_spec,
)
from lib.orchestration.field_spec_validation import validate_field_specs

MAX_OBJECTIVE_LEN = 4000
MAX_LIST_ITEMS = 20
MAX_LIST_ITEM_LEN = 500

_TABLES = _rust_call('specs.bootstrap', {})
_GENERIC_ROLE_SCHEMA = _TABLES['generic_role_schema']
ROLE_PARAM_SCHEMA = {**_TABLES['role_param_schema']}
_ROLE_INFRA_KEYS = frozenset({'tier', 'isolation', 'emits', 'name', 'io'})
ROLE_EXECUTION_FIELDS = tuple(_TABLES['role_execution_fields'])
ROLE_EXECUTION_KEYS = frozenset(spec['key'] for spec in ROLE_EXECUTION_FIELDS)


def role_param_schema(role: str) -> list[dict]:
    """Return the shared FieldSpec list for a role or the generic fallback."""
    return _rust_call('specs.role_param_schema', {'role': str(role or '')})


def _validate_role_params(role: str, where: str, params: dict,
                          errors: list, warnings: list,
                          path: str = '') -> None:
    """Validate structured role params against their backend-owned FieldSpecs."""
    validate_field_specs(
        role_param_schema(role),
        where=where,
        params=params,
        owner_kind='role',
        owner_name=role,
        infra_keys=_ROLE_INFRA_KEYS,
        errors=errors,
        warnings=warnings,
        max_text_length=MAX_OBJECTIVE_LEN,
        max_list_items=MAX_LIST_ITEMS,
        max_list_item_length=MAX_LIST_ITEM_LEN,
        path_prefix=f'{path}/params' if path else '',
    )


__all__ = [
    'MAX_LIST_ITEMS', 'MAX_LIST_ITEM_LEN', 'MAX_OBJECTIVE_LEN',
    'ROLE_EXECUTION_FIELDS', 'ROLE_EXECUTION_KEYS', 'ROLE_PARAM_SCHEMA',
    'VALID_PARAM_KINDS', '_GENERIC_ROLE_SCHEMA', '_ROLE_INFRA_KEYS',
    '_validate_role_params', 'field_spec', 'role_param_schema',
]
