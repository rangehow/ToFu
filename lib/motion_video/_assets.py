"""lib/motion_video/_assets.py — Scene asset store (Rust-backed ref/ext validation; thin filesystem I/O)."""

from __future__ import annotations

import hashlib
import os
import shutil

from lib.json_store import write_bytes_atomic
from lib.log import get_logger
from lib.slides._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ['asset_root', 'store_bytes', 'store_file', 'materialise',
           'scene_asset_dir', 'verify_asset_refs', 'extract_local_refs',
           'SCENE_ASSET_SUBDIR', 'ALLOWED_EXTENSIONS', 'AssetError']

SCENE_ASSET_SUBDIR = 'assets'

ALLOWED_EXTENSIONS = frozenset({
    '.png', '.jpg', '.jpeg', '.webp', '.avif', '.gif', '.svg',
    '.mp4', '.webm',
    '.otf', '.ttf', '.woff', '.woff2',
})


class AssetError(Exception):
    """A refused asset operation (bad extension, missing source, escape)."""


def asset_root() -> str:
    """The shared, content-addressed asset library."""
    from lib.motion_video._env import motion_root
    path = os.path.join(motion_root(), 'assets')
    os.makedirs(path, exist_ok=True)
    return path


def scene_asset_dir(scene_dir: str) -> str:
    path = os.path.join(scene_dir, SCENE_ASSET_SUBDIR)
    os.makedirs(path, exist_ok=True)
    return path


def _ext_of(name: str) -> str:
    """Validate + return the lowercase extension of a filename OR a suffix."""
    try:
        return str(_rust_call('motion_assets_ext_of', {'name': str(name or '')}))
    except ValueError as exc:
        raise AssetError(str(exc)) from exc


def store_bytes(data: bytes, *, suffix: str) -> str:
    """Put ``data`` in the library under its content hash; return the path."""
    if not data:
        raise AssetError('refusing to store an empty asset')
    ext = _ext_of(suffix)
    digest = hashlib.sha256(data).hexdigest()[:20]
    dest = os.path.join(asset_root(), f'{digest}{ext}')
    if os.path.isfile(dest) and os.path.getsize(dest) == len(data):
        logger.info('[Assets] reuse %s (%d bytes, already in the library)',
                    os.path.basename(dest), len(data))
        return dest
    write_bytes_atomic(dest, data)
    logger.info('[Assets] stored %s (%d bytes)', os.path.basename(dest),
                len(data))
    return dest


def store_file(path: str) -> str:
    """Copy an existing file into the library by content hash."""
    if not os.path.isfile(path):
        raise AssetError(f'no such asset file: {path}')
    with open(path, 'rb') as f:
        data = f.read()
    return store_bytes(data, suffix=os.path.splitext(path)[1])


def materialise(library_path: str, scene_dir: str, *,
                name: str = '') -> tuple[str, str]:
    """Link a library asset into ``scene_dir``; return ``(rel_path, tier)``."""
    if not os.path.isfile(library_path):
        raise AssetError(f'library asset missing: {library_path}')
    dest_dir = scene_asset_dir(scene_dir)
    base = name or os.path.basename(library_path)
    _ext_of(base)
    dest = os.path.join(dest_dir, base)
    rel = os.path.join(SCENE_ASSET_SUBDIR, base)

    if os.path.lexists(dest):
        if os.path.isfile(dest):
            return rel, 'existing'
        os.unlink(dest)

    for tier, fn in (('hardlink', os.link),
                     ('symlink', os.symlink),
                     ('copy', shutil.copy2)):
        try:
            fn(library_path, dest)
        except OSError as e:
            logger.info('[Assets] %s failed for %s (%s) — trying the next '
                        'tier', tier, base, e.__class__.__name__)
            continue
        except Exception as e:
            logger.warning('[Assets] %s raised for %s: %s', tier, base, e)
            continue
        if not os.path.isfile(dest):
            try:
                os.unlink(dest)
            except OSError as _e:
                logger.debug('[Assets] cleanup of unusable %s: %s', dest, _e)
            continue
        logger.info('[Assets] materialised %s into %s via %s', base,
                    scene_dir, tier)
        return rel, tier
    raise AssetError(f'could not materialise {library_path} into {dest_dir} '
                     '(hardlink, symlink and copy all failed)')


def extract_local_refs(html: str) -> list[str]:
    """Every LOCAL file reference in ``html`` (skips data:/http(s):/#anchors)."""
    return list(_rust_call('motion_assets_extract_local_refs', {'html': html or ''}))


def verify_asset_refs(html: str, scene_dir: str) -> list[str]:
    """Findings for every local asset reference that will not render."""
    findings = list(_rust_call('motion_assets_verify_refs', {
        'html': html or '',
        'scene_dir': str(scene_dir or ''),
    }))
    if findings:
        logger.warning('[Assets] %d unusable asset reference(s) in %s',
                       len(findings), scene_dir)
    return findings
