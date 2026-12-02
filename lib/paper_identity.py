"""Dependency-light paper identity and storage paths (pure-Rust backed)."""

import os

from lib._core_lib_rust_bridge import call as _rust_call
from lib.log import get_logger

logger = get_logger(__name__)

BASE_DIR = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

try:
    from lib.runtime.runtime_paths import uploads_root as _uploads_root
    PAPER_DIR = os.path.join(_uploads_root(), 'papers')
except Exception as e:  # pragma: no cover - defensive startup fallback
    logger.debug('[Paper:Identity] uploads_root unavailable, using tree: %s', e)
    PAPER_DIR = os.path.join(BASE_DIR, 'uploads', 'papers')
PAPER_IMG_DIR = os.path.join(PAPER_DIR, 'images')
os.makedirs(PAPER_DIR, exist_ok=True)
os.makedirs(PAPER_IMG_DIR, exist_ok=True)


def _paper_hash(text):
    if not text:
        return ''
    return str(_rust_call('paper.hash', {'text': str(text)}))


def _safe_hash_dir(phash):
    if not phash or not isinstance(phash, str):
        return None
    return _rust_call('paper.safe_hash_dir', {'phash': phash})


def resolve_paper_hash(client_hash, text):
    phash = _safe_hash_dir((client_hash or '').strip())
    return phash if phash else _paper_hash(text)


__all__ = [
    'BASE_DIR', 'PAPER_DIR', 'PAPER_IMG_DIR',
    '_paper_hash', '_safe_hash_dir', 'resolve_paper_hash',
]
