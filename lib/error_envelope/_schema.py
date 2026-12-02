"""Canonical structure and OpenAPI schema for typed error envelopes (Rust-backed)."""

from __future__ import annotations

from typing import Any

from lib.error_envelope._rust_bridge import call as _rust_call

_REQUIRED_ENVELOPE_FIELDS: dict[str, type] = {
    'kind': str, 'severity': str, 'retryable': bool, 'message': str,
    'hint': str, 'detail': str, 'model': str, 'context': str,
    'source': str, 'raw': str,
}
_OPTIONAL_ENVELOPE_FIELDS: dict[str, type] = {'titleKey': str, 'hintKey': str}
_CORE_FIELDS = frozenset((*_REQUIRED_ENVELOPE_FIELDS, *_OPTIONAL_ENVELOPE_FIELDS))
_SEVERITIES = ('warning', 'error')


def _is_complete_envelope(error: dict[str, Any]) -> bool:
    """Return whether *error* satisfies the durable runtime contract."""
    if not isinstance(error, dict):
        return False
    return bool(_rust_call('ee_is_complete_envelope', {'envelope': error}, strict=False))


def typed_error_envelope_schema() -> dict[str, Any]:
    """Build a fresh OpenAPI 3.1 schema for the typed envelope payload."""
    return _rust_call('ee_schema', {})


__all__ = ['typed_error_envelope_schema']
