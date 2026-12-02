"""Declarative, cross-backend plugin storage manifest validation."""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib.storage._ops_rust_bridge import call as _ops_call


class ManifestError(ValueError):
    pass


def _map_manifest_error(error_type: str, message: str, _c: str | None = None, _d: Any = None) -> Exception | None:
    if error_type in ('ManifestError', 'ValueError'):
        return ManifestError(message)
    return None


def _wire_doc_value(item: Any) -> Any:
    if isinstance(item, bytes):
        return {'__bytes_marker__': True}
    if item is None or isinstance(item, (str, int, float, bool, list, dict)):
        return item
    return {'__unsupported__': True}


def validate_manifest(value: Mapping[str, Any]) -> dict[str, Any]:
    """Return a normalized manifest or fail before it reaches a driver."""
    if not isinstance(value, Mapping):
        raise ManifestError('manifest must be an object')
    return _ops_call(
        'storage.manifest.validate',
        {'value': dict(value)},
        error_mapper=_map_manifest_error,
    )


def validate_document(table: Mapping[str, Any], value: Mapping[str, Any]) -> dict[str, Any]:
    if not isinstance(value, Mapping):
        raise ManifestError('document must be an object')
    document = dict(value)
    _ops_call(
        'storage.manifest.validate_document',
        {
            'table': dict(table),
            'value': {k: _wire_doc_value(v) for k, v in document.items()},
        },
        error_mapper=_map_manifest_error,
    )
    return document


__all__ = ['ManifestError', 'validate_document', 'validate_manifest']
