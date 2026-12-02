"""Shared value validation for backend-authored role/control FieldSpecs (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.validation_issues import report_validation_issue


def validate_field_specs(
    schema: list[dict],
    *,
    where: str,
    params: dict,
    owner_kind: str,
    owner_name: str,
    infra_keys: frozenset[str] = frozenset(),
    errors: list,
    warnings: list,
    max_text_length: int,
    max_list_items: int | None = None,
    max_list_item_length: int | None = None,
    path_prefix: str = '',
) -> None:
    """Validate ``params`` against one shared backend ``FieldSpec`` list."""
    # Preserve strictList tuple rejection before JSON array serialization.
    strict_keys = {spec['key'] for spec in schema if spec.get('strictList')}
    sanitized_params = {
        k: ('__non_list__' if k in strict_keys and isinstance(v, tuple) else v)
        for k, v in params.items()
    }
    res = _rust_call('specs.validate_field_specs', {
        'schema': schema,
        'where': where,
        'params': sanitized_params,
        'owner_kind': owner_kind,
        'owner_name': owner_name,
        'infra_keys': list(infra_keys),
        'max_text_length': max_text_length,
        'max_list_items': max_list_items,
        'max_list_item_length': max_list_item_length,
        'path_prefix': path_prefix,
    })
    for diag in res['errors']:
        report_validation_issue(
            errors, diag['message'], code=diag['code'], path=diag['path'])
    for diag in res['warnings']:
        report_validation_issue(
            warnings, diag['message'], code=diag['code'], path=diag['path'])


__all__ = ['validate_field_specs']
