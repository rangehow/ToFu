"""CSS bundler — minify + content-hash app stylesheets (pure-Rust backed)."""

import os
import time

from lib._core_lib_rust_bridge import call as _rust_call
from lib.log import get_logger

logger = get_logger(__name__)

BASE_DIR = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
STATIC_DIR = os.path.join(BASE_DIR, 'static')
STYLES_PATH = os.path.join(STATIC_DIR, 'styles.css')
SETTINGS_PATH = os.path.join(STATIC_DIR, 'settings.css')

_states = {
    'styles': {'hash': None, 'filename': None, 'mtime': 0, 'size': -1},
    'settings': {'hash': None, 'filename': None, 'mtime': 0, 'size': -1},
}
_SOURCE_PATHS = {'styles': STYLES_PATH, 'settings': SETTINGS_PATH}


def _minify_css(src: str) -> str:
    return str(_rust_call('css.minify', {'src': str(src)}))


def _stat_signature(path=STYLES_PATH):
    try:
        st = os.stat(path)
        return st.st_mtime, st.st_size
    except OSError as e:
        logger.warning('[CSSBundle] Cannot stat %s: %s', os.path.basename(path), e)
        return 0, -1


def _clean_old_minified(keep_filename, stem='styles'):
    try:
        for f in os.listdir(STATIC_DIR):
            if (f.startswith(stem + '-') and f.endswith('.css')
                    and f != keep_filename):
                try:
                    os.remove(os.path.join(STATIC_DIR, f))
                except OSError as e:
                    logger.debug('[CSSBundle] Failed to remove old %s: %s', f, e)
    except OSError as e:
        logger.debug('[CSSBundle] Failed to clean old minified files: %s', e)


def _build_minified(stem='styles'):
    src_path = _SOURCE_PATHS[stem]
    try:
        with open(src_path, 'r', encoding='utf-8') as f:
            data = f.read()
    except OSError as e:
        logger.warning('[CSSBundle] Cannot read %s.css: %s', stem, e)
        return None, None

    bundled = _rust_call('css.bundle_content', {'src': data})
    content_hash = str(bundled['hash'])
    filename = f'{stem}-{content_hash}.css'
    out_path = os.path.join(STATIC_DIR, filename)

    if not os.path.exists(out_path):
        minified = str(bundled['minified'])
        try:
            with open(out_path, 'w', encoding='utf-8') as f:
                f.write(minified)
        except OSError as e:
            logger.error('[CSSBundle] Failed to write %s: %s', out_path, e)
            return None, None
        saved = len(data) - len(minified)
        logger.info('[CSSBundle] Built %s (%dKB → %dKB, saved %dKB)', filename,
                    len(data) // 1024, len(minified) // 1024, saved // 1024)
        _clean_old_minified(filename, stem)
    return content_hash, filename


def _filename_for(stem):
    state = _states[stem]
    mtime, size = _stat_signature(_SOURCE_PATHS[stem])
    if (state['filename'] is None
            or mtime != state['mtime']
            or size != state['size']
            or not os.path.exists(os.path.join(STATIC_DIR, state['filename']))):
        h, fn = _build_minified(stem)
        if fn is None:
            return None
        state['hash'] = h
        state['filename'] = fn
        state['mtime'] = mtime
        state['size'] = size
    return state['filename']


def _hash_for(stem):
    if _filename_for(stem) and _states[stem]['hash']:
        return _states[stem]['hash']
    return f'fallback-{int(time.time()) // 60}'


def _link_tag_for(stem):
    fn = _filename_for(stem)
    if fn:
        return f'<link rel="stylesheet" href="static/{fn}">'
    return f'<link rel="stylesheet" href="static/{stem}.css?v={_hash_for(stem)}">'


def get_styles_link_tag():
    return _link_tag_for('styles')


def get_settings_link_tag():
    return _link_tag_for('settings')
