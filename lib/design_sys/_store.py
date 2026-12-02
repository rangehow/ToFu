"""lib/design_sys/_store.py — content-addressed asset store (Rust-backed)."""

from __future__ import annotations

import base64
import os

from lib.error_envelope._rust_bridge import call as _call, register_error_type
from lib.log import get_logger

logger = get_logger(__name__)
__all__ = ['store_root', 'store_bytes', 'materialise', 'AssetStoreError', 'ALLOWED_EXTENSIONS']


class AssetStoreError(Exception):
    """Refused or failed asset-store operation."""


register_error_type('AssetStoreError', lambda _resp, msg: AssetStoreError(msg))


def __getattr__(name: str):
    if name == 'ALLOWED_EXTENSIONS':
        val = frozenset(_call('ds_store_constants')['allowed_extensions'])
        globals()[name] = val
        return val
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


def store_root() -> str:
    from lib.runtime.runtime_paths import data_root
    path = os.path.join(data_root(), 'design_sys')
    os.makedirs(path, exist_ok=True)
    return path


def _ext_of(name: str) -> str:
    return str(_call('ds_store_validate_ext', {'name': name or ''}))


def store_bytes(data: bytes, *, name: str, subdir: str = '', sha256: str = '') -> str:
    """Store ``data`` content-addressed with optional SHA-256 pin check."""
    res = _call('ds_store_bytes', {
        'root': store_root(), 'name': name, 'subdir': subdir, 'sha256': sha256,
        'data_b64': base64.b64encode(data or b'').decode('ascii'),
    })
    if res.get('stored'):
        logger.info('[DesignStore] stored %s (%d bytes)', name, res['size'])
    return str(res['path'])


def materialise(library_path: str, dest_dir: str, *, name: str = '') -> tuple[str, str]:
    """Link a stored asset into ``dest_dir``; return ``(rel_path, tier)``."""
    res = _call('ds_store_materialise', {'library_path': library_path, 'dest_dir': dest_dir, 'name': name})
    for fb in res.get('fallbacks') or ():
        logger.info('[DesignStore] %s failed for %s (%s) — next tier', fb['tier'], fb['base'], fb['error'])
    return str(res['rel']), str(res['tier'])
