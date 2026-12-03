"""Three-layer site pack loading with hot reload (Rust merge/validation)."""

from __future__ import annotations

from dataclasses import asdict
import threading
from pathlib import Path

from lib.config_dir import config_path
from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

from ._manifest import PackManifest, _manifest_from_dict

logger = get_logger(__name__)

_CORE_DIR = Path(__file__).parent / 'data'
MAX_PACKS = 64
MAX_PACK_FILE_BYTES = 262_144

_lock = threading.RLock()
_cache: dict[str, PackManifest] = {}
_cache_signature: tuple | None = None


def _layer_directories() -> tuple[Path, ...]:
    """Pack directories in override order (later wins by pack id)."""
    from tofu_extensions import bundle_directories
    return (_CORE_DIR, *bundle_directories('site_packs'), Path(config_path('site_packs')))


def _signature(directories: tuple[Path, ...]) -> tuple:
    entries = []
    for directory in directories:
        if not directory.is_dir():
            continue
        try:
            for path in sorted(directory.glob('*.json')):
                try:
                    stat = path.stat()
                    entries.append((str(path), stat.st_mtime_ns, stat.st_size))
                except OSError:
                    entries.append((str(path), -1, -1))
        except OSError as exc:
            logger.warning('[SitePacks] pack directory unreadable %s: %s', directory, exc)
    return tuple(entries)


def load_packs() -> dict[str, PackManifest]:
    """Return the merged pack registry (id → manifest), hot-reloaded."""
    global _cache, _cache_signature
    directories = _layer_directories()
    signature = _signature(directories)
    with _lock:
        if signature == _cache_signature:
            return dict(_cache)
        raw_entries = []
        for directory in directories:
            if not directory.is_dir():
                continue
            for path in sorted(directory.glob('*.json')):
                try:
                    size = path.stat().st_size
                    text = '' if size > MAX_PACK_FILE_BYTES else path.read_text(encoding='utf-8')
                    raw_entries.append({
                        'source': str(path), 'filename': path.name,
                        'size': size, 'raw_text': text,
                    })
                except OSError as exc:
                    logger.warning('[SitePacks] skipping unreadable pack %s: %s', path.name, exc)
        merged = _tail_call('site_packs.merge_pack_layers', {
            'entries': raw_entries,
            'max_packs': MAX_PACKS,
        })
        for msg in merged['warnings']:
            logger.warning('%s', msg)
        for msg in merged['debugs']:
            logger.debug('%s', msg)
        packs = {pid: _manifest_from_dict(doc) for pid, doc in merged['packs'].items()}
        _cache = packs
        _cache_signature = signature
        return dict(packs)


def pack_auth_catalog() -> list[dict]:
    """Project pack auth sections into the auth_sources catalog shape."""
    packs_payload = [
        {'name': p.name, 'domains': list(p.domains),
         'auth': asdict(p.auth) if p.auth is not None else None}
        for p in load_packs().values()
    ]
    return _tail_call('site_packs.pack_auth_catalog', {'packs': packs_payload})


def reset_cache_for_tests() -> None:
    global _cache, _cache_signature
    with _lock:
        _cache = {}
        _cache_signature = None
