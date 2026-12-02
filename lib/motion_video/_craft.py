"""lib/motion_video/_craft.py — deep craft corpus indexing & resolution (Rust-backed; thin HTTP/ZIP install)."""

from __future__ import annotations

import os
import threading

from lib.log import get_logger
from lib.slides._rust_bridge import call as _rust_call
from lib.weak_lock_pool import WeakLockPool

logger = get_logger(__name__)

__all__ = ['craft_root', 'ensure_craft_corpus', 'craft_index',
           'craft_reference', 'craft_available', 'CRAFT_PACKS']

CRAFT_PACKS = ('hyperframes-motion', 'hyperframes-design')
_INDEX_FILES = ('rules-index.md', 'blueprints-index.md')
_MAX_REFERENCE_BYTES = 24_000
_MAX_INDEX_BYTES = 40_000
_INSTALL_LOCKS = WeakLockPool(threading.RLock)


def craft_root() -> str:
    """Directory holding the managed craft corpus (under the motion root)."""
    from lib.motion_video._env import motion_root
    path = os.path.join(motion_root(), 'craft')
    os.makedirs(path, exist_ok=True)
    return path


def _pack_dir(pack: str) -> str:
    return os.path.join(craft_root(), pack)


def craft_available() -> bool:
    """True when at least one pack is already on disk (no network touched)."""
    return bool(_rust_call('motion_craft_available', {'craft_root': craft_root()}))


def ensure_craft_corpus(*, download: bool = True, timeout: int = 180) -> bool:
    """Serialize one shared destination during first installation."""
    with _INSTALL_LOCKS.lock_for(craft_root()):
        return _ensure_craft_corpus(download=download, timeout=timeout)


def _ensure_craft_corpus(*, download: bool = True, timeout: int = 180) -> bool:
    """Materialise the craft packs into the managed root. Returns availability."""
    if craft_available():
        return True
    if not download:
        return False

    try:
        from lib.skills.catalog import (_HYPERFRAMES_SKILLS_PREFIX,
                                        _HYPERFRAMES_ZIP)
    except Exception as e:
        logger.warning('[Craft] cannot read the catalog constants: %s', e)
        return False

    import io
    import zipfile

    from lib.http_transport.client import http_get
    try:
        resp = http_get(_HYPERFRAMES_ZIP, timeout=timeout)
        data = getattr(resp, 'content', b'') or b''
        code = getattr(resp, 'status_code', 0)
    except Exception as e:
        logger.warning('[Craft] fetch failed (%s) — the author will work from '
                       'the in-tree guide only', e)
        return False
    if code != 200 or len(data) < 10_000:
        logger.warning('[Craft] rejected the archive (HTTP %s, %d bytes)',
                       code, len(data))
        return False

    wanted = tuple(f'{_HYPERFRAMES_SKILLS_PREFIX}/{p}/' for p in CRAFT_PACKS)
    written = 0
    try:
        with zipfile.ZipFile(io.BytesIO(data)) as zf:
            for info in zf.infolist():
                if info.is_dir():
                    continue
                rel = info.filename.split('/', 1)[-1]
                match = next((w for w in wanted if rel.startswith(w)), '')
                if not match:
                    continue
                if os.path.splitext(rel)[1].lower() not in ('.md', '.html'):
                    continue
                pack = match.rsplit('/', 2)[-2]
                tail = rel[len(match):]
                dest = os.path.join(_pack_dir(pack), tail)
                root = os.path.realpath(_pack_dir(pack))
                if not os.path.realpath(dest).startswith(root + os.sep):
                    logger.warning('[Craft] refusing escaping path %r', rel)
                    continue
                os.makedirs(os.path.dirname(dest), exist_ok=True)
                with zf.open(info) as src, open(dest, 'wb') as out:
                    out.write(src.read())
                written += 1
    except Exception as e:
        logger.warning('[Craft] archive extraction failed: %s', e, exc_info=True)
        return craft_available()

    logger.info('[Craft] corpus ready: %d file(s) across %s', written,
                ', '.join(CRAFT_PACKS))
    return craft_available()


def _drop_dead_entries(body: str, pack: str) -> str:
    """Remove index entries whose target file does not exist in the pack."""
    return str(_rust_call('motion_craft_drop_dead_entries', {
        'body': body or '',
        'pack_dir': _pack_dir(pack),
    }))


def _design_index() -> str:
    """Synthesise a listing for the design pack, which ships no index."""
    return str(_rust_call('motion_craft_design_index', {'craft_root': craft_root()}))


def craft_index(*, max_bytes: int = _MAX_INDEX_BYTES) -> str:
    """The pack INDEXES, concatenated — name + summary + tags per entry."""
    return str(_rust_call('motion_craft_index', {
        'craft_root': craft_root(),
        'max_bytes': int(max_bytes),
    }))


def _resolve(name: str) -> str:
    """Path of a reference by loose name, or ''. Never escapes the corpus."""
    return str(_rust_call('motion_craft_resolve', {
        'craft_root': craft_root(),
        'name': str(name or ''),
    }))


def craft_reference(name: str, *, max_bytes: int = _MAX_REFERENCE_BYTES) -> str:
    """The FULL text of one rule / blueprint / frame preset, or an honest miss."""
    return str(_rust_call('motion_craft_reference', {
        'craft_root': craft_root(),
        'name': str(name or ''),
        'max_bytes': int(max_bytes),
    }))
