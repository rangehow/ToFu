"""lib/doc_parser — Document text extraction for non-PDF formats (Rust-backed)."""

from lib.log import get_logger
from lib.doc_parser._dispatch import extract_document_text, is_supported_document

logger = get_logger(__name__)

__all__ = ['extract_document_text', 'is_supported_document']
