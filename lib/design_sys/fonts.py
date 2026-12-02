"""lib/design_sys/fonts.py — curated typeface registry (Rust-backed)."""

from __future__ import annotations

import base64
from dataclasses import dataclass
import os
import threading

from lib.error_envelope._rust_bridge import call as _call
from lib.log import get_logger
from lib.weak_lock_pool import WeakLockPool

logger = get_logger(__name__)
__all__ = ['FontFace', 'FONT_REGISTRY', 'LICENSES', 'get_font', 'resolve_font',
           'canonical_font_family', 'list_fonts', 'get_pairing', 'ensure_font',
           'font_face_block', 'stage_font_into_scene', 'registry_summary']

_MIN_FONT_BYTES = 8192
_FONT_FETCH_LOCKS = WeakLockPool(threading.RLock)
_CATALOG_ATTRS = frozenset({'LICENSES', 'FONT_REGISTRY', '_BY_ID', '_BY_FAMILY', '_FAMILY_ALIASES', '_PAIRINGS'})


@dataclass(frozen=True)
class FontSource:
    weight: int
    url: str
    sha256: str
    size: int
    fmt: str


@dataclass(frozen=True)
class FontFace:
    id: str
    family: str
    label: str
    roles: tuple = ()
    scenarios: tuple = ()
    sources: tuple = ()
    license_id: str = ''
    fallback_stack: str = 'sans-serif'
    note: str = ''


def _ensure_catalog() -> dict:
    g = globals()
    if 'FONT_REGISTRY' not in g:
        cat = _call('ds_fonts_catalog')
        faces = tuple(
            FontFace(
                id=f['id'], family=f['family'], label=f['label'],
                roles=tuple(f['roles']), scenarios=tuple(f['scenarios']),
                sources=tuple(FontSource(**s) for s in f['sources']),
                license_id=f['license_id'], fallback_stack=f['fallback_stack'], note=f['note'],
            )
            for f in cat['registry']
        )
        g['LICENSES'] = cat['licenses']
        g['FONT_REGISTRY'] = faces
        g.setdefault('_BY_ID', {f.id: f for f in faces})
        g.setdefault('_BY_FAMILY', {f.family.casefold(): f for f in faces})
        g.setdefault('_FAMILY_ALIASES', dict(cat['family_aliases']))
        g.setdefault('_PAIRINGS', {k: tuple(v) for k, v in cat['pairings'].items()})
    return g['_BY_ID']


def __getattr__(name: str):
    if name in _CATALOG_ATTRS:
        _ensure_catalog()
        return globals()[name]
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


def get_font(font_id: str) -> FontFace | None:
    return _ensure_catalog().get(font_id)


def resolve_font(value: str) -> FontFace | None:
    key = str(value or '').strip()
    if not key:
        return None
    by_id = _ensure_catalog()
    if key in by_id:
        return by_id[key]
    fid = _call('ds_fonts_resolve', {'value': key})
    return by_id.get(fid) if fid else None


def canonical_font_family(value: str, *, fallback: str = '') -> str:
    return str(_call('ds_fonts_canonical_family', {'value': str(value or ''), 'fallback': fallback}))


def list_fonts(*, scenario: str = '', role: str = '') -> list:
    by_id = _ensure_catalog()
    return [by_id[fid] for fid in _call('ds_fonts_list', {'scenario': scenario, 'role': role}) if fid in by_id]


def get_pairing(scenario: str) -> tuple:
    by_id = _ensure_catalog()
    return tuple(by_id[fid] for fid in _call('ds_fonts_pairing', {'scenario': scenario}))


def _store_dir() -> str:
    from lib.design_sys._store import store_root
    return os.path.join(store_root(), 'fonts')


def ensure_font(font_id: str, weight: int, *, download: bool = True, timeout: int = 120) -> str:
    """Path in the design asset library to one (face, weight), or ''."""
    face = get_font(font_id)
    if face is None:
        logger.warning('[Fonts] unknown font id %r', font_id)
        return ''
    store_dir = _store_dir()
    sel = _call('ds_fonts_select_weight', {
        'font_id': font_id, 'weight': int(weight), 'store_dir': store_dir,
        'sources': [{'weight': s.weight, 'url': s.url, 'sha256': s.sha256, 'size': s.size, 'fmt': s.fmt}
                    for s in face.sources],
    })
    if not sel.get('found'):
        logger.warning('[Fonts] %s has no weight near %s', font_id, weight)
        return ''
    src, cached, suffix = sel['source'], sel['cached'], sel['suffix']
    with _FONT_FETCH_LOCKS.lock_for(cached):
        if os.path.isfile(cached) and os.path.getsize(cached) == src['size']:
            return cached
        if not download:
            return ''
        from lib.http_transport.client import http_get
        try:
            resp = http_get(src['url'], timeout=timeout)
            data, code = getattr(resp, 'content', b'') or b'', getattr(resp, 'status_code', 0)
        except Exception as e:
            logger.warning('[Fonts] fetch failed for %s w%s: %s', font_id, src['weight'], e)
            return ''
        if code != 200 or len(data) < _MIN_FONT_BYTES:
            logger.warning('[Fonts] rejected %s w%s (HTTP %s, %d bytes)', font_id, src['weight'], code, len(data))
            return ''
        from lib.design_sys._store import store_root
        res = _call('ds_fonts_install_alias', {
            'store_root': store_root(), 'store_dir': store_dir, 'font_id': font_id,
            'weight': src['weight'], 'suffix': suffix, 'sha256': src['sha256'], 'cached': cached,
            'data_b64': base64.b64encode(data).decode('ascii'),
        })
        if not res.get('ok'):
            logger.warning('[Fonts] %s', res.get('error', 'install failed'))
            return ''
        logger.info('[Fonts] %s w%s ready: %s (%d bytes)', font_id, src['weight'], res['path'], res['bytes'])
        return str(res['path'])


def font_face_block(faces: list, *, rel_paths: dict) -> str:
    return str(_call('ds_fonts_face_block', {
        'faces': [{'id': f.id, 'family': f.family,
                   'sources': [{'weight': s.weight, 'fmt': s.fmt} for s in f.sources]} for f in faces],
        'rel_paths': [{'font_id': k[0], 'weight': int(k[1]), 'rel': v}
                      for k, v in (rel_paths or {}).items() if isinstance(k, tuple) and len(k) == 2 and v],
    }))


def stage_font_into_scene(scene_dir: str, font_id: str, weight: int) -> str:
    try:
        from lib.design_sys._store import materialise
        path = ensure_font(font_id, weight)
        if not path:
            return ''
        rel, _tier = materialise(path, scene_dir, name=f'{font_id}-w{weight}{os.path.splitext(path)[1]}')
        return rel
    except Exception as e:
        logger.warning('[Fonts] staging %s w%s into %s failed: %s', font_id, weight, scene_dir, e)
        return ''


def registry_summary() -> str:
    return str(_call('ds_fonts_registry_summary'))
