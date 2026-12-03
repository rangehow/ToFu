"""lib/pdf_parser/core.py — Unified PDF parsing entry point (text + images)."""

import sys

from lib.billing import _rust_bridge
from lib.log import get_logger
from lib.pdf_parser import _common as _pdf_common
from lib.pdf_parser._common import PYMUPDF_LOCK
from lib.pdf_parser.admission import CLASSIC_PDF_ADMISSION

logger = get_logger(__name__)

try:
    import pymupdf
except ImportError:
    try:
        import fitz as pymupdf  # PyMuPDF <1.24.3 legacy module name
    except ImportError:
        pymupdf = None  # type: ignore[assignment]
        logger.debug('pymupdf not available in core — guarded by HAS_PYMUPDF')

from lib.pdf_parser.images import detect_and_clip_figures
from lib.pdf_parser.policy import (
    bounded_pdf_image_count,
    bounded_pdf_image_width,
    bounded_pdf_pages,
    bounded_pdf_text_chars,
    resolve_classic_pdf_budget,
)
from lib.pdf_parser.text import _extract_pdf_text_with_meta_without_admission

__all__ = ['parse_pdf']


def _parse_pdf_without_admission(pdf_bytes: bytes, *,
                                 max_text_chars: int = 0,
                                 max_image_width: int = 1024,
                                 max_images: int | None = None,
                                 min_img_dim: int = 80,
                                 min_img_bytes: int = 2000,
                                 progress_callback=None,
                                 text_mode: str = 'rich',
                                 max_pages: int = 0,
) -> dict:
    if text_mode not in ('rich', 'structured', 'fast'):
        logger.debug('[PDF] parse_pdf: unknown text_mode=%r, coercing to rich', text_mode)
        text_mode = 'rich'

    budget = resolve_classic_pdf_budget()
    max_chars = bounded_pdf_text_chars(max_text_chars, budget)
    page_limit = bounded_pdf_pages(max_pages, budget)
    image_limit = bounded_pdf_image_count(max_images)
    image_width = bounded_pdf_image_width(max_image_width)
    text_pages_done = 0

    def _text_cb(done, total):
        nonlocal text_pages_done
        try:
            text_pages_done = max(text_pages_done, int(done))
        except (TypeError, ValueError, OverflowError):
            pass
        if progress_callback is not None:
            try:
                progress_callback('text', done, total)
            except Exception as e:
                logger.debug('[PDF] progress_callback raised (ignored): %s', e)

    text, extractor = _extract_pdf_text_with_meta_without_admission(
        pdf_bytes, max_chars, progress_callback=_text_cb, mode=text_mode, max_pages=page_limit,
    )
    text = text or ''
    pymupdf4llm_ok, pymupdf4llm_reason = _pdf_common.pymupdf4llm_status()

    with PYMUPDF_LOCK:
        doc = pymupdf.open(stream=pdf_bytes, filetype="pdf")
        try:
            total_pages = len(doc)
            meta = _rust_bridge.call('pdf_core_compute_metadata', {
                'total_pages': total_pages,
                'page_limit': page_limit,
                'text_pages_done': text_pages_done,
                'text_len': len(text),
                'text_tail': text[-256:],
                'max_chars': None if max_chars == sys.maxsize else max_chars,
                'extractor': extractor,
                'pymupdf4llm_ok': bool(pymupdf4llm_ok),
                'pymupdf4llm_reason': pymupdf4llm_reason,
                'image_limit': image_limit,
                'image_width': image_width,
            })
            pages_to_process = int(meta['pages_to_process'])
            images = []
            if image_limit is None or image_limit > 0:
                for pi in range(pages_to_process):
                    if image_limit is not None and len(images) >= image_limit:
                        break
                    for img in detect_and_clip_figures(
                        doc[pi], pi, total_pages,
                        max_image_width=image_width, min_dim=min_img_dim, min_bytes=min_img_bytes,
                    ):
                        if image_limit is not None and len(images) >= image_limit:
                            break
                        images.append(img)
                    if progress_callback is not None:
                        try:
                            progress_callback('images', pi + 1, pages_to_process)
                        except Exception as e:
                            logger.debug('[PDF] progress_callback raised (ignored): %s', e)
        finally:
            doc.close()

    return {
        'text': text,
        'images': images,
        'totalPages': total_pages,
        'processedPages': meta['processed_pages'],
        'textLength': len(text),
        'truncated': meta['truncated'],
        'isScanned': meta['is_scanned'],
        'method': meta['method'],
        'extractor': extractor,
        'warnings': meta['warnings'],
        'limits': meta['limits'],
    }


def parse_pdf(pdf_bytes: bytes, *,
              max_text_chars: int = 0,
              max_image_width: int = 1024,
              max_images: int | None = None,
              min_img_dim: int = 80,
              min_img_bytes: int = 2000,
              progress_callback=None,
              text_mode: str = 'rich',
              max_pages: int = 0,
) -> dict:
    """Track one direct parse through its exact native lifecycle."""
    lease = CLASSIC_PDF_ADMISSION.reserve()
    try:
        return _parse_pdf_without_admission(
            pdf_bytes, max_text_chars=max_text_chars, max_image_width=max_image_width,
            max_images=max_images, min_img_dim=min_img_dim, min_img_bytes=min_img_bytes,
            progress_callback=progress_callback, text_mode=text_mode, max_pages=max_pages,
        )
    finally:
        lease.release()
