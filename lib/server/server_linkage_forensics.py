"""Boot-time libstdc++ soname binding forensics (extracted from server.py)."""

import os

from lib.log import get_logger
from lib.runtime._rust_bridge import call as _rust_call

logger = get_logger(__name__)


def capture_linkage_forensics():
    """Return the ``libstdc++ soname -> …`` diagnostic string, never raising."""
    try:
        with open('/proc/self/maps', 'r') as mf:
            paths = _rust_call('server.misc.parse_maps_libstdcxx', {'maps_text': mf.read()})
        state_kind, error = 'mapped', None
        if not paths:
            try:
                import ctypes
                ctypes.CDLL('libstdc++.so.6')
                with open('/proc/self/maps', 'r') as mf:
                    paths = _rust_call('server.misc.parse_maps_libstdcxx', {'maps_text': mf.read()})
                state_kind = 'would_resolve' if paths else 'unresolvable'
            except Exception as exc:
                logger.debug('libstdc++ resolution probe failed: %s', exc)
                state_kind, error = 'probe_failed', str(exc)
        return _rust_call('server.misc.format_linkage_forensics', {
            'state_kind': state_kind,
            'paths': paths,
            'error': error,
            'ld_preload': os.environ.get('LD_PRELOAD'),
            'ld_library_path': os.environ.get('LD_LIBRARY_PATH'),
        })
    except Exception as exc:
        logger.debug('libstdc++ linkage forensics unavailable: %s', exc)
        return 'libstdc++ soname -> unavailable'
