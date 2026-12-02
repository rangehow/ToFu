"""lib/desktop_dist/installer_art.py — wrap-time NSIS wizard header art."""
from __future__ import annotations

import os
from lib.log import get_logger
from serverctl_pkg._rust_bridge import call as _rust_call

logger = get_logger(__name__)
PAGE_DU = (266, 130)
BAND_DU = (0, 0, 266, 38)
BAND_HEIGHT_DU = 38
PAGE_PX = (798, 422)
_BAND_LINE_PX = 4
BAND_PX = (PAGE_PX[0], round(BAND_DU[3] / PAGE_DU[1] * PAGE_PX[1]) + _BAND_LINE_PX)
_LOGO = os.path.join(
    os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))),
    'static', 'icons', 'logo.png',
)


def render(out_dir: str, app_name: str, version: str) -> dict:
    """Render the four wizard header-band bitmaps into ``out_dir`` via Rust."""
    pages = _rust_call('desktop_dist_installer_art_render', {
        'out_dir': out_dir, 'app_name': app_name, 'version': version, 'logo_path': _LOGO,
    })
    logger.info('[InstallerArt] rendered %d header bands for %s v%s into %s',
                len(pages), app_name, version, out_dir)
    return pages


__all__ = ['render', 'PAGE_DU', 'PAGE_PX', 'BAND_DU', 'BAND_PX', 'BAND_HEIGHT_DU']
