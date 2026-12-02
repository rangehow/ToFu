"""Shared stored-definition version value and schema policy (Rust-backed)."""

from __future__ import annotations

from typing import TypeGuard

from lib.orchestration._rust_bridge import call as _rust_call


def is_definition_version(value: object) -> TypeGuard[int]:
    return _rust_call('contracts.is_definition_version', {'value': value})


def require_definition_version(
    value: object,
    *,
    field: str = 'definition version',
    nullable: bool = False,
) -> int | None:
    return _rust_call('contracts.require_definition_version', {
        'value': value, 'field': field, 'nullable': nullable,
    })


def definition_version_schema(*, nullable: bool = False) -> dict:
    return _rust_call('contracts.definition_version_schema', {'nullable': nullable})


__all__ = [
    'definition_version_schema', 'is_definition_version',
    'require_definition_version',
]
