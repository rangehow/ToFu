"""Stored-definition response projection and write concurrency protocol (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call


def definition_entry_summary(entry: dict) -> dict | None:
    """Project one stored entry into the stable definition-list shape."""
    return _rust_call('contracts.definition_entry_summary', {'entry': entry})


def project_definition_list(items: list[dict]) -> dict:
    return _rust_call('contracts.project_definition_list', {'items': items})


def project_definition_entry(entry: dict, *, inspection: dict | None = None) -> dict:
    return _rust_call('contracts.project_definition_entry', {
        'entry': entry, 'inspection': inspection,
    })


def parse_definition_write_precondition(raw_value: str | None) -> int:
    """Parse the definition ``If-Match`` token without HTTP dependencies."""
    return _rust_call('contracts.parse_definition_write_precondition', {
        'raw_value': raw_value,
    })


def definition_write_version_token(version: int) -> str:
    """Format one response/precondition token from the published syntax."""
    return _rust_call('contracts.definition_write_version_token', {'version': version})


def definition_write_conflict(
    expected_updated_at: int,
    current_updated_at: int,
    *,
    operation: str = 'replace',
) -> dict:
    return _rust_call('contracts.definition_write_conflict', {
        'expected_updated_at': expected_updated_at,
        'current_updated_at': current_updated_at,
        'operation': operation,
    })


__all__ = [
    'definition_entry_summary', 'definition_write_conflict',
    'definition_write_version_token', 'parse_definition_write_precondition',
    'project_definition_entry', 'project_definition_list',
]
