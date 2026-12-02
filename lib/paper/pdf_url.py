"""Direct PDF-URL ingest helpers for the paper reader's fetch stream (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.paper._rust_bridge import call as _rust_call

logger = get_logger(__name__)

_PDF_URL_MAX_LEN = 2000


def looks_like_pdf_url(value) -> bool:
    """Cheap structural check: an http(s) URL whose path ends in ``.pdf``."""
    return bool(_rust_call('looks_like_pdf_url', {'value': value}, sanitize=True))


def _sanitized_url_basename(url: str) -> str:
    """Last URL path segment, decoded and reduced to a safe display basename."""
    return _rust_call('sanitized_url_basename', {'url': str(url or '')})


def pdf_url_cache_name(url: str) -> str:
    """Deterministic cache filename for one direct PDF URL."""
    return _rust_call('pdf_url_cache_name', {'url': str(url or '')})


def fetch_pdf_link_title(url: str) -> str:
    """Best-effort document title: the PDF's /Title metadata, else the filename stem."""
    stem = _rust_call('title_from_pdf_url', {'url': str(url or '')})
    try:
        import fitz  # pymupdf — lazy: keeps the PDF engine off this import path

        from lib.safe_fetch import fetch_public_bytes

        body, _ct, _final = fetch_public_bytes(
            url, max_bytes=_title_probe_max_bytes(), timeout=20,
        )
        with fitz.open(stream=body, filetype='pdf') as doc:
            title = (doc.metadata or {}).get('title') or ''
            title = ' '.join(title.split())
            if title:
                return title[:300]
    except Exception as exc:
        logger.debug('[Paper:PdfUrl] metadata title probe failed: %s', exc)
    return stem


def _title_probe_max_bytes() -> int:
    return 200 * 1024 * 1024


__all__ = [
    'fetch_pdf_link_title', 'looks_like_pdf_url', 'pdf_url_cache_name',
]
