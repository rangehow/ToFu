"""Moonshot-flavoured JSON Schema wire projection (pure-Rust backed)."""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib.tools import _rust_bridge as _bridge


def project_mfjs_schema(
    schema: Mapping[str, Any], *, path: str = '$',
) -> tuple[Mapping[str, Any], tuple[str, ...], str]:
    """Return a copy projected to documented MFJS, repair paths, and error."""
    if not isinstance(schema, Mapping):
        return schema, (), f'{path} must be an object schema'
    res = _bridge.call(
        'project_mfjs_schema',
        {'schema': dict(schema), 'path': path},
        sanitize=True,
    )
    error = str(res.get('error') or '')
    repairs = tuple(res.get('repairs') or ())
    if error or res.get('unchanged'):
        return schema, repairs, error
    return res['schema'], repairs, ''


def mfjs_schema_error(
    schema: Mapping[str, Any], *, path: str = '$', root: bool = True,
) -> str:
    """Return the first documented MFJS violation, or an empty string."""
    if not isinstance(schema, Mapping):
        return f'{path} must be an object schema'
    return str(
        _bridge.call(
            'mfjs_schema_error',
            {'schema': dict(schema), 'path': path, 'root': bool(root)},
            sanitize=True,
        )
        or ''
    )
