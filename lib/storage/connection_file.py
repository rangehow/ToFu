"""Authenticated handoff between co-located app and storage containers.

Validation and atomic 0600 fsync publication run in pure Rust (`packages/tofu-storage-ops`).
"""

from __future__ import annotations

import json
import os
from pathlib import Path
from typing import Any

from lib.storage._ops_rust_bridge import call as _ops_call
from lib.storage.protocol import PROTOCOL_VERSION


CONNECTION_FILE_FORMAT = 'tofu.storage-connection/v1'
_NATIVE_SCHEMA = json.loads(
    (Path(__file__).resolve().parents[2] / 'contracts/native_storage_connection_v2.json')
    .read_text(encoding='utf-8'))
NATIVE_CONNECTION_FILE_FORMAT = _NATIVE_SCHEMA['properties']['format']['const']
_MAX_CONNECTION_FILE_BYTES = _NATIVE_SCHEMA['x-maxBytes']


def _base_payload() -> dict[str, Any]:
    return {
        'v1_format': CONNECTION_FILE_FORMAT,
        'v1_protocol': PROTOCOL_VERSION,
        'native_schema': _NATIVE_SCHEMA,
    }


def resolve_connection_file(raw_path: str | os.PathLike[str]) -> Path:
    """Resolve an absolute connection path whose parent already exists."""
    path = Path(raw_path)
    if not path.is_absolute():
        raise RuntimeError('TOFU_STORAGE_CONNECTION_FILE must be absolute')
    parent = path.parent.resolve()
    if not parent.is_dir():
        raise RuntimeError('storage connection-file directory does not exist')
    return parent / path.name


def _validate_document(document: Any) -> dict[str, Any]:
    return _ops_call('storage.connection_file.validate', {'document': document, **_base_payload()})


def read_connection_file(path: Path) -> dict[str, Any]:
    """Read and validate one private, non-symlink connection document."""
    return _ops_call('storage.connection_file.read', {'path': os.fspath(path), **_base_payload()})


def write_connection_file(
    path: Path, *, host: str, port: int, token: str, backend: str,
) -> None:
    """Atomically publish one fsynced private connection document."""
    write_connection_document(path, {
        'format': CONNECTION_FILE_FORMAT,
        'protocol': PROTOCOL_VERSION,
        'host': host,
        'port': port,
        'token': token,
        'backend': backend,
    })


def write_connection_document(path: Path, document: dict[str, Any]) -> None:
    """Publish either negotiated transport through the same private file owner."""
    _ops_call(
        'storage.connection_file.write',
        {'path': os.fspath(path), 'document': document, **_base_payload()},
    )


def remove_connection_file(path: Path, *, token: str) -> bool:
    """Remove only the document still carrying this Sidecar's token."""
    return bool(_ops_call(
        'storage.connection_file.remove',
        {'path': os.fspath(path), 'token': token, **_base_payload()},
    ))


__all__ = [
    'CONNECTION_FILE_FORMAT',
    'read_connection_file',
    'remove_connection_file',
    'resolve_connection_file',
    'write_connection_file',
    'write_connection_document',
    'NATIVE_CONNECTION_FILE_FORMAT',
]
