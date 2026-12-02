"""lib/doc_parser/_plain.py — Plain-text + binary fallback text extraction (Rust-backed)."""

import base64

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)

_UNLIMITED_SENTINEL = 1 << 53


def _wire_limit(limit: int) -> int | None:
    return None if limit >= _UNLIMITED_SENTINEL else int(limit)


def _binary_text_extract(file_bytes: bytes, limit: int) -> str:
    """Last-resort text extraction from binary Office files."""
    max_scan = len(file_bytes) if limit >= _UNLIMITED_SENTINEL else min(len(file_bytes), max(0, limit) * 3)
    return str(_tail_call('doc_parser.binary_text_extract', {
        'raw_b64': base64.b64encode(file_bytes[:max_scan]).decode('ascii'),
        'limit': _wire_limit(limit),
    }))


def _extract_plaintext(file_bytes: bytes, filename: str, limit: int) -> dict:
    """Extract text from plain-text files with encoding detection."""
    plan = _tail_call('doc_parser.plaintext_plan', {
        'head_b64': base64.b64encode(file_bytes[:4]).decode('ascii'),
        'filename': filename,
    })
    warnings: list[str] = []
    text: str | None = None

    for encoding in plan['candidates']:
        try:
            text = file_bytes.decode(encoding)
            if encoding not in ('utf-8', 'utf-8-sig'):
                logger.debug('[DocParser] Decoded %s with %s', filename, encoding)
            break
        except (UnicodeDecodeError, LookupError) as exc:
            logger.debug('[doc_parser] _extract_plaintext caught %s: %s', type(exc).__name__, exc)

    if text is None:
        try:
            from charset_normalizer import from_bytes
            best = from_bytes(file_bytes).best()
            if best is not None:
                text = str(best)
        except Exception as exc:
            logger.debug('[DocParser] charset-normalizer unavailable/failed: %s', exc)

    if text is None:
        try:
            text = file_bytes.decode('latin-1')
            warnings.append('Encoding was uncertain; decoded as latin-1')
        except UnicodeDecodeError as exc:
            logger.debug('[DocParser] latin-1 fallback decode failed: %s', exc)

    if text is None:
        text = file_bytes.decode('utf-8', errors='replace')
        warnings.append('File contains non-UTF-8 characters (lossy decode)')

    fin = _tail_call('doc_parser.finalize_plaintext', {
        'text_len': len(text),
        'limit': _wire_limit(limit),
        'ext': plan['ext'],
        'warnings': warnings,
    })
    if fin['keep_len'] < len(text):
        text = text[:fin['keep_len']]

    logger.info('[DocParser] Extracted plaintext %s (%s): %s chars',
                filename, plan['ext'], f'{len(text):,}')
    return {
        'text': text,
        'textLength': fin['textLength'],
        'totalPages': fin['totalPages'],
        'isScanned': fin['isScanned'],
        'method': fin['method'],
        'warnings': fin['warnings'],
    }
