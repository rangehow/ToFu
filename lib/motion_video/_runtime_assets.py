"""Pinned browser-side runtime assets for motion compositions (Rust-backed verification/rewrite)."""

from __future__ import annotations

import hashlib
import os
import shutil

from lib.log import get_logger
from lib.slides._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ['GSAP_REL_PATH', 'ensure_gsap', 'localise_gsap_html']

GSAP_VERSION = '3.14.2'
GSAP_FILENAME = f'gsap-{GSAP_VERSION}.min.js'
GSAP_REL_PATH = f'assets/{GSAP_FILENAME}'
GSAP_URL = f'https://cdn.jsdelivr.net/npm/gsap@{GSAP_VERSION}/dist/gsap.min.js'
GSAP_SHA256 = 'c174bfce53a729418d57a8ad8625e7247c793a22fef8e2851e3cfa3de9cd8280'
_MIN_GSAP_BYTES = 60_000


def _valid(path: str) -> bool:
    return bool(_rust_call('motion_runtime_assets_verify_gsap', {
        'path': str(path or ''),
        'expected_sha256': str(GSAP_SHA256),
        'min_bytes': int(_MIN_GSAP_BYTES),
    }))


def _atomic_bytes(path: str, data: bytes) -> None:
    from lib.json_store import write_bytes_atomic
    write_bytes_atomic(path, data)


def ensure_gsap(scene_dir: str, *, download: bool = True,
                timeout: int = 30) -> str:
    """Stage the verified GSAP runtime into ``scene_dir`` and return its path."""
    target = os.path.join(scene_dir, *GSAP_REL_PATH.split('/'))
    if _valid(target):
        return GSAP_REL_PATH

    vendored = os.path.join(os.path.dirname(__file__), 'vendor', GSAP_FILENAME)
    cached = vendored
    if not _valid(vendored):
        from lib.motion_video._env import motion_root
        cached = os.path.join(motion_root(), 'vendor', GSAP_FILENAME)
    if not _valid(cached):
        if not download:
            return ''
        try:
            from lib.http_transport.client import http_get
            response = http_get(GSAP_URL, timeout=timeout)
            data = getattr(response, 'content', b'') or b''
            code = int(getattr(response, 'status_code', 0) or 0)
        except Exception as e:
            logger.warning('[MotionVideo] GSAP fetch failed: %s', e)
            return ''
        digest = hashlib.sha256(data).hexdigest()
        if (code != 200 or len(data) < _MIN_GSAP_BYTES
                or digest != GSAP_SHA256):
            logger.warning('[MotionVideo] rejected GSAP runtime (HTTP %s, '
                           '%d bytes, sha256=%s)', code, len(data), digest)
            return ''
        try:
            _atomic_bytes(cached, data)
        except OSError as e:
            logger.warning('[MotionVideo] could not cache GSAP: %s', e)
            return ''

    try:
        os.makedirs(os.path.dirname(target), exist_ok=True)
        from lib.json_store import atomic_output_path
        with atomic_output_path(target) as tmp:
            shutil.copy2(cached, tmp)
    except OSError as e:
        logger.warning('[MotionVideo] could not stage GSAP into %s: %s',
                       scene_dir, e)
        return ''
    return GSAP_REL_PATH if _valid(target) else ''


def localise_gsap_html(html: str, scene_dir: str) -> str:
    """Make a composition independent of CDN/network access."""
    rel = ensure_gsap(scene_dir)
    if not rel:
        return html
    return str(_rust_call('motion_runtime_assets_localise_gsap_html', {
        'html': html or '',
        'rel': rel,
    }))
