"""lib/doc_parser/_dispatch.py — Format-routing entrypoints (Rust-backed)."""

import os
import sys

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

from lib.doc_parser._legacy import (
    _extract_doc_legacy,
    _extract_ppt_legacy,
    _extract_xls_legacy,
)
from lib.doc_parser._office import _extract_docx, _extract_pptx, _extract_xlsx
from lib.doc_parser._plain import _extract_plaintext

logger = get_logger(__name__)


def is_supported_document(filename: str) -> bool:
    """Check if a filename has a supported document extension."""
    ext = os.path.splitext(filename)[1].lower()
    return bool(_tail_call('doc_parser.is_supported_ext', {'ext': ext}))


def extract_document_text(file_bytes: bytes, filename: str, max_chars: int = 0,
                          *, robust: bool = False) -> dict:
    """Extract text from a document file."""
    route = _tail_call('doc_parser.route_filename', {
        'filename': filename,
        'max_chars': int(max_chars or 0),
    })
    limit = route['limit'] if route['limit'] is not None else sys.maxsize
    handler = route['handler']
    if handler == 'docx':
        return _extract_docx(file_bytes, limit)
    if handler == 'doc':
        return _extract_doc_legacy(file_bytes, limit)
    if handler == 'pptx':
        return _extract_pptx(file_bytes, limit)
    if handler == 'ppt':
        return _extract_ppt_legacy(file_bytes, limit)
    if handler == 'xlsx':
        return _extract_xlsx(file_bytes, limit, robust=robust)
    if handler == 'xls':
        return _extract_xls_legacy(file_bytes, limit)
    if handler == 'plaintext':
        return _extract_plaintext(file_bytes, filename, limit)
    return route['unsupported_result']
