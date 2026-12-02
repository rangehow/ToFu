"""lib/qr.py — QR codes as a first-class display payload (pure-Rust backed)."""

from __future__ import annotations

import base64
import os
import uuid

from lib._core_lib_rust_bridge import call as _rust_call
from lib.log import get_logger

logger = get_logger(__name__)

_UPPER_HALF = '\u2580'
_LOWER_HALF = '\u2584'
_FULL_BLOCK = '\u2588'
_NBSP = '\xa0'
_SOLID = frozenset({_FULL_BLOCK, '#', '@', '\u2593', '\u2592', '\u25a0'})
_BLANK = frozenset({' ', _NBSP, '.', '-', '_'})
_MIN_MODULES = 21
_MAX_MODULES = 177
_ART_GLYPHS = tuple(sorted(_SOLID | {_UPPER_HALF, _LOWER_HALF}))
_MAX_SCAN_CHARS = 512 * 1024
_MAX_QRS = 4
_MIN_BLOCK_LINES = 8


def qr_png_data_uri(payload: str, *, scale: int = 6, border: int = 3) -> str:
    """Encode *payload* as a QR PNG ``data:`` URI."""
    if not payload:
        logger.warning('[QR] qr_png_data_uri called with empty payload')
        return ''
    try:
        import qrcode
    except ImportError as e:
        logger.error('[QR] qrcode package unavailable — cannot generate: %s', e)
        return ''
    try:
        qr = qrcode.QRCode(box_size=scale, border=border)
        qr.add_data(payload)
        qr.make()
        return matrix_to_png_data_uri(
            [[1 if v else 0 for v in row] for row in qr.get_matrix()],
            scale=scale, quiet=0)
    except Exception as e:
        logger.error('[QR] generation failed for %d-char payload: %s',
                     len(payload), e, exc_info=True)
        return ''


def save_qr_png(payload: str, dest_dir: str, *,
                filename: str = '', scale: int = 6, border: int = 3) -> str:
    """Write a QR PNG into *dest_dir* and return its basename."""
    uri = qr_png_data_uri(payload, scale=scale, border=border)
    if not uri:
        return ''
    name = filename or f'qr_{uuid.uuid4().hex}.png'
    path = os.path.join(dest_dir, os.path.basename(name))
    try:
        raw = base64.b64decode(uri.split(',', 1)[1])
        with open(path, 'wb') as fh:
            fh.write(raw)
    except Exception as e:
        logger.error('[QR] failed writing PNG to %s: %s', path, e, exc_info=True)
        return ''
    logger.info('[QR] wrote %s (%d bytes)', path, len(raw))
    return os.path.basename(path)


def qr_login_question(payload: str, *, prompt: str = '',
                      alt: str = 'QR code') -> str:
    """Build an ``ask_human`` question body that displays a scannable QR."""
    from lib.runtime.runtime_paths import uploads_root

    dest = os.path.join(uploads_root(), 'images')
    try:
        os.makedirs(dest, exist_ok=True)
    except OSError as e:
        logger.error('[QR] cannot create image dir %s: %s', dest, e)
        return ''
    name = save_qr_png(payload, dest)
    if not name:
        return ''
    head = prompt or 'Scan this QR code to continue, then confirm below.'
    return f'{head}\n\n![{alt}](/api/images/{name})\n'


def matrix_to_png_data_uri(matrix, *, scale: int = 6, quiet: int = 4) -> str:
    """Render a module matrix (1 = dark) to a PNG ``data:`` URI via pure-Rust encoder."""
    if not matrix or not matrix[0]:
        return ''
    try:
        return str(_rust_call('qr.matrix_to_png_data_uri', {
            'matrix': [[1 if v else 0 for v in row] for row in matrix],
            'scale': int(scale),
            'quiet': int(quiet),
        }))
    except Exception as e:
        logger.error('[QR] matrix render failed: %s', e, exc_info=True)
        return ''


def is_valid_qr_matrix(m) -> bool:
    """True when *m* is dimensionally a QR symbol with all three corner finders."""
    if not m or not m[0]:
        return False
    return bool(_rust_call('qr.is_valid_matrix', {'matrix': m}, sanitize=True, strict=False))


def detect_terminal_qr_matrices(text: str):
    """Find QR symbols rendered as terminal art in *text*."""
    if not text or len(text) > _MAX_SCAN_CHARS:
        return []
    if not any(g in text for g in _ART_GLYPHS):
        return []
    found = list(_rust_call('qr.detect_terminal_matrices', {'text': str(text)}))
    if found:
        logger.info('[QR] recovered %d scannable QR symbol(s) from terminal art',
                    len(found))
    return found


def terminal_qr_images(text: str, *, scale: int = 6):
    """Terminal art -> inline-renderable image descriptors."""
    out = []
    for i, m in enumerate(detect_terminal_qr_matrices(text)):
        uri = matrix_to_png_data_uri(m, scale=scale)
        if not uri:
            continue
        out.append({
            'uri': uri,
            'format': 'png',
            'filename': f'qr-{i + 1}.png' if i else 'qr.png',
            'modules': len(m),
            'source': 'terminal',
        })
    return out


def qr_signature(descriptor) -> str:
    """Stable identity for a recovered QR, keyed on its rendered image URI."""
    if not isinstance(descriptor, dict):
        return ''
    uri = descriptor.get('uri') or ''
    if not uri:
        return ''
    return str(_rust_call('qr.signature', {'uri': str(uri)}))


class LiveQrScanner:
    """Incrementally scan a growing terminal buffer for QR art."""

    _MIN_GROWTH = 512
    _TAIL_CHARS = 96 * 1024

    def __init__(self):
        self._seen: set[str] = set()
        self._last_len = 0

    def scan(self, buffer: str):
        if not buffer:
            return []
        n = len(buffer)
        if n - self._last_len < self._MIN_GROWTH and self._last_len:
            return []
        window = buffer[-self._TAIL_CHARS:] if n > self._TAIL_CHARS else buffer
        if not any(g in window for g in _ART_GLYPHS):
            self._last_len = n
            return []
        if window.count('\n') < _MIN_BLOCK_LINES:
            self._last_len = n
            return []
        self._last_len = n
        fresh = []
        try:
            for d in terminal_qr_images(window):
                sig = qr_signature(d)
                if not sig or sig in self._seen:
                    continue
                self._seen.add(sig)
                fresh.append(d)
        except Exception as e:
            logger.warning('[QR] live scan failed (non-fatal): %s', e)
            return []
        if fresh:
            logger.info('[QR] live scan surfaced %d new QR code(s) mid-command',
                        len(fresh))
        return fresh


__all__ = [
    'qr_png_data_uri',
    'save_qr_png',
    'qr_login_question',
    'matrix_to_png_data_uri',
    'is_valid_qr_matrix',
    'detect_terminal_qr_matrices',
    'terminal_qr_images',
    'qr_signature',
    'LiveQrScanner',
]
