"""lib/motion_video/_fonts.py — CJK sans typeface as a managed asset (Rust-backed analysis; thin fc-list/HTTP I/O)."""

from __future__ import annotations

import os
import threading

from lib.log import get_logger
from lib.slides._rust_bridge import call as _rust_call
from lib.weak_lock_pool import WeakLockPool

logger = get_logger(__name__)

__all__ = ['CJK_SANS_FAMILY', 'ensure_cjk_sans', 'font_face_css',
           'declared_font_families', 'undeclared_font_families',
           'installed_cjk_families', 'has_installed_cjk_sans',
           'has_cjk_text', 'self_supplied_cjk_families',
           'cjk_fallback_findings']

CJK_SANS_FAMILY = 'Tofu Sans SC'

_SOURCES = (
    ('https://cdn.jsdelivr.net/fontsource/fonts/noto-sans-sc@latest/'
     'chinese-simplified-400-normal.woff2', '.woff2'),
    ('https://github.com/notofonts/noto-cjk/raw/main/Sans/SubsetOTF/SC/'
     'NotoSansSC-Regular.otf', '.otf'),
)

_MIN_FONT_BYTES = 200_000
_INSTALL_LOCKS = WeakLockPool(threading.RLock)


def installed_cjk_families() -> list[str]:
    """Families fontconfig can resolve for Chinese text, via ``fc-list``."""
    import subprocess
    from lib.motion_video._env import build_render_env
    try:
        out = subprocess.run(['fc-list', ':lang=zh', '-f', '%{family}\n'],
                             capture_output=True, text=True, timeout=20,
                             env=build_render_env())
    except Exception as e:
        logger.debug('[Fonts] fc-list unavailable: %s', e)
        return []
    return list(_rust_call('motion_fonts_parse_fc_list', {'stdout': out.stdout or ''}))


def has_installed_cjk_sans() -> bool:
    """True when a SANS CJK face is already installed system-wide."""
    return bool(_rust_call('motion_fonts_has_cjk_sans_in_families', {
        'families': installed_cjk_families(),
    }))


def ensure_cjk_sans(*, download: bool = True, timeout: int = 90) -> str:
    """Serialize one shared destination during first installation."""
    from lib.motion_video._assets import asset_root
    with _INSTALL_LOCKS.lock_for(asset_root()):
        return _ensure_cjk_sans(download=download, timeout=timeout)


def _ensure_cjk_sans(*, download: bool = True, timeout: int = 90) -> str:
    """Path in the asset library to a CJK **sans** face, or ''."""
    from lib.motion_video._assets import asset_root, store_bytes

    try:
        for name in sorted(os.listdir(asset_root())):
            if name.startswith('cjk-sans.'):
                path = os.path.join(asset_root(), name)
                if os.path.getsize(path) >= _MIN_FONT_BYTES:
                    return path
    except OSError as e:
        logger.debug('[Fonts] cannot scan the asset library: %s', e)

    if not download:
        return ''

    from lib.http_transport.client import http_get
    for url, suffix in _SOURCES:
        try:
            resp = http_get(url, timeout=timeout)
            data = getattr(resp, 'content', b'') or b''
            code = getattr(resp, 'status_code', 0)
        except Exception as e:
            logger.warning('[Fonts] fetch failed for %s: %s', url, e)
            continue
        if code != 200 or len(data) < _MIN_FONT_BYTES:
            logger.warning('[Fonts] rejected %s (HTTP %s, %d bytes — under the '
                           '%d-byte floor, so it is not a real font)',
                           url, code, len(data), _MIN_FONT_BYTES)
            continue
        stored = store_bytes(data, suffix=suffix)
        alias = os.path.join(os.path.dirname(stored), f'cjk-sans{suffix}')
        try:
            if not os.path.lexists(alias):
                os.link(stored, alias)
        except OSError:
            try:
                import shutil
                shutil.copy2(stored, alias)
            except OSError as e:
                logger.debug('[Fonts] alias creation failed: %s', e)
                alias = stored
        logger.info('[Fonts] CJK sans ready: %s (%d bytes)', alias, len(data))
        return alias
    logger.warning('[Fonts] no CJK sans could be fetched — compositions will '
                   'fall back to whatever fontconfig resolves (a SERIF on '
                   'this host)')
    return ''


def font_face_css(rel_path: str, *, family: str = CJK_SANS_FAMILY) -> str:
    """The ``@font-face`` block a composition must carry to use the face."""
    return str(_rust_call('motion_fonts_font_face_css', {
        'rel_path': str(rel_path or ''),
        'family': str(family or CJK_SANS_FAMILY),
    }))


def declared_font_families(html: str) -> set[str]:
    """Families the document declares via ``@font-face``."""
    return set(_rust_call('motion_fonts_declared_families', {'html': html or ''}))


def undeclared_font_families(html: str) -> list[str]:
    """Families the document USES but neither declares nor can rely on."""
    return list(_rust_call('motion_fonts_undeclared_families', {'html': html or ''}))


def has_cjk_text(html: str) -> bool:
    """True when the composition draws CJK ideographs."""
    return bool(_rust_call('motion_fonts_has_cjk_text', {'html': html or ''}))


def self_supplied_cjk_families(html: str) -> set[str]:
    """Families the document declares via ``@font-face`` AND actually ships."""
    return set(_rust_call('motion_fonts_self_supplied_cjk', {'html': html or ''}))


def cjk_fallback_findings(html: str, scene_dir: str = '') -> list[str]:
    """Findings when a CJK composition leans on the HOST's fallback face."""
    _ = scene_dir
    return list(_rust_call('motion_fonts_cjk_fallback_findings', {'html': html or ''}))
