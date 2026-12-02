"""lib/pdf_parser/text.py — Core text extraction from PDF (Rust-backed postprocessing/assembly)."""

import sys

from lib.billing import _rust_bridge
from lib.log import get_logger
from lib.pdf_parser._common import (
    HAS_PYMUPDF4LLM, PYMUPDF_LOCK, import_preserving_quad_corrections,
    pymupdf, pymupdf4llm_available, pymupdf4llm_module,
)
from lib.pdf_parser.admission import CLASSIC_PDF_ADMISSION
from lib.pdf_parser.math import postprocess_math_blocks
from lib.pdf_parser.policy import bounded_pdf_pages, bounded_pdf_text_chars, resolve_classic_pdf_budget
from lib.pdf_parser.postprocess import cleanup_markdown

logger = get_logger(__name__)
__all__ = ['extract_pdf_text', 'extract_pdf_text_with_meta', 'validate_pdf_bytes']

_pymupdf_rag = None
_pymupdf_rag_tried = False
_MAX_PAGE_MARKDOWN_CHARS = 32_000
_MAX_PAGE_MARKDOWN_TO_RAW_RATIO = 8


def validate_pdf_bytes(pdf_bytes):
    if not pdf_bytes or len(pdf_bytes) < 32:
        return False, 0, f'empty or truncated file ({len(pdf_bytes or b"")} bytes)'
    if pymupdf is None:
        return True, 0, ''
    doc = None
    try:
        with PYMUPDF_LOCK:
            doc = pymupdf.open(stream=pdf_bytes, filetype='pdf')
            pages = doc.page_count
        return (True, pages, '') if pages >= 1 else (False, 0, 'PDF has no pages')
    except Exception as e:
        return False, 0, f'{type(e).__name__}: {e}'
    finally:
        if doc is not None:
            try:
                doc.close()
            except Exception:
                pass


def _safe_progress(cb, page: int, total: int) -> None:
    if cb is not None:
        try:
            cb(page, total)
        except Exception:
            pass


def _truncate_with_marker(text: str, limit: int, marker: str) -> str:
    return _rust_bridge.call('pdf_text_truncate_with_marker', {'text': text, 'limit': int(limit), 'marker': marker})


def _load_pymupdf_rag():
    global _pymupdf_rag, _pymupdf_rag_tried
    if not _pymupdf_rag_tried:
        _pymupdf_rag_tried = True
        try:
            import contextlib, io
            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                _pymupdf_rag = import_preserving_quad_corrections('pymupdf4llm.helpers.pymupdf_rag')
        except Exception:
            pass
    return _pymupdf_rag


def _to_markdown_classic(md_doc, **kw):
    rag = _load_pymupdf_rag()
    return rag.to_markdown(md_doc, **kw) if rag is not None else pymupdf4llm_module().to_markdown(md_doc, **kw)


def _classic_header_info(md_doc):
    rag = _load_pymupdf_rag()
    if rag is None or not hasattr(rag, 'IdentifyHeaders'):
        return False
    try:
        return rag.IdentifyHeaders(md_doc)
    except Exception:
        return False


def _raw_page_text(md_doc, page_index: int) -> str:
    try:
        return md_doc[page_index].get_text() or ''
    except Exception:
        return ''


def _extract_classic_page(md_doc, page_index, header_info, total_pages):
    page_fallbacks, page_md = 0, ''
    try:
        chunks = _to_markdown_classic(md_doc, pages=[page_index], page_chunks=True, show_progress=False, table_strategy='lines_strict', hdr_info=header_info)
        if chunks:
            c0 = chunks[0]
            page_md = c0.get('text', '') if isinstance(c0, dict) else str(c0)
    except Exception as e:
        logger.warning('[PDF] pymupdf4llm page %d/%d failed (%s); using raw text', page_index + 1, total_pages, e, exc_info=True)
        page_md, page_fallbacks = _raw_page_text(md_doc, page_index), 1
    raw_page = _raw_page_text(md_doc, page_index) if len(page_md) > _MAX_PAGE_MARKDOWN_CHARS else None
    cleaned = _rust_bridge.call('pdf_text_clean_page', {'page_md': page_md, 'raw_page': raw_page, 'max_page_chars': _MAX_PAGE_MARKDOWN_CHARS, 'max_ratio': _MAX_PAGE_MARKDOWN_TO_RAW_RATIO})
    return cleaned['text'], page_fallbacks + (1 if cleaned['used_raw'] else 0)


def extract_pdf_text(pdf_bytes: bytes, max_chars: int = 0, url: str = '', progress_callback=None, mode: str = 'rich', max_pages: int = 0) -> str:
    return extract_pdf_text_with_meta(pdf_bytes, max_chars=max_chars, url=url, progress_callback=progress_callback, mode=mode, max_pages=max_pages)[0]


def extract_pdf_text_with_meta(pdf_bytes: bytes, max_chars: int = 0, url: str = '', progress_callback=None, mode: str = 'rich', max_pages: int = 0):
    lease = CLASSIC_PDF_ADMISSION.reserve()
    try:
        return _extract_pdf_text_with_meta_without_admission(pdf_bytes, max_chars=max_chars, url=url, progress_callback=progress_callback, mode=mode, max_pages=max_pages)
    finally:
        lease.release()


def _extract_pdf_text_with_meta_without_admission(pdf_bytes: bytes, max_chars: int = 0, url: str = '', progress_callback=None, mode: str = 'rich', max_pages: int = 0):
    budget = resolve_classic_pdf_budget()
    limit, page_limit = bounded_pdf_text_chars(max_chars, budget), bounded_pdf_pages(max_pages, budget)
    rust_limit = None if limit == sys.maxsize else int(limit)

    if mode == 'structured':
        try:
            with PYMUPDF_LOCK:
                probe = pymupdf.open(stream=pdf_bytes, filetype='pdf')
                try:
                    if page_limit and len(probe) > page_limit:
                        mode = 'rich'
                finally:
                    probe.close()
        except Exception:
            pass
    if mode == 'structured':
        try:
            from lib.pdf_parser.docling import extract_pdf_text_docling
            md = extract_pdf_text_docling(pdf_bytes, max_chars=limit, url=url, progress_callback=progress_callback)
            if md is not None:
                md = cleanup_markdown(postprocess_math_blocks(md))
                if len(md) > limit:
                    md = _truncate_with_marker(md, limit, f'PDF text truncated at {limit:,} characters by the resource budget')
                return md, 'docling'
        except Exception as e:
            logger.warning('[PDF] structured mode error %s (falling back)', e, exc_info=True)

    if HAS_PYMUPDF4LLM and mode != 'fast' and pymupdf4llm_available():
        try:
            with PYMUPDF_LOCK:
                md_doc = pymupdf.open(stream=pdf_bytes, filetype='pdf')
                try:
                    n = len(md_doc)
                    pages_to_process = min(n, page_limit or n)
                    _safe_progress(progress_callback, 0, n)
                    parts, total, char_truncated, page_fallbacks = [], 0, False, 0
                    header_info = _classic_header_info(md_doc)
                    for pi in range(pages_to_process):
                        page_md, pf = _extract_classic_page(md_doc, pi, header_info, n)
                        page_fallbacks += pf
                        if total + len(page_md) > limit:
                            if rem := max(0, limit - total):
                                parts.append(page_md[:rem])
                            char_truncated = True
                            _safe_progress(progress_callback, pi + 1, n)
                            break
                        parts.append(page_md)
                        total += len(page_md)
                        _safe_progress(progress_callback, pi + 1, n)
                finally:
                    md_doc.close()
            assembled = _rust_bridge.call('pdf_text_assemble', {'parts': parts, 'separator': '\n\n---\n\n', 'collapse_newlines': False, 'limit': rust_limit, 'pages_to_process': pages_to_process, 'total_pages': n, 'char_truncated': char_truncated, 'range_reason': 'by the caller range'})
            return assembled['text'], ('pymupdf4llm-partial' if page_fallbacks else 'pymupdf4llm')
        except Exception as e:
            logger.warning('pymupdf4llm failed (%s), falling back to pymupdf raw', e, exc_info=True)

    try:
        with PYMUPDF_LOCK:
            doc = pymupdf.open(stream=pdf_bytes, filetype='pdf')
            try:
                n = len(doc)
                pages_to_process = min(n, page_limit or n)
                _safe_progress(progress_callback, 0, n)
                parts, total, char_truncated = [], 0, False
                for pi in range(pages_to_process):
                    raw = doc[pi].get_text()
                    if total + len(raw) > limit:
                        if rem := max(0, limit - total):
                            parts.append(raw[:rem])
                        char_truncated = True
                    else:
                        total += len(raw)
                        parts.append(raw)
                    _safe_progress(progress_callback, pi + 1, n)
                    if char_truncated:
                        break
            finally:
                doc.close()
        if not parts:
            return '[PDF: no extractable text]', 'error'
        assembled = _rust_bridge.call('pdf_text_assemble', {'parts': parts, 'separator': '\n\n', 'collapse_newlines': True, 'limit': rust_limit, 'pages_to_process': pages_to_process, 'total_pages': n, 'char_truncated': char_truncated, 'range_reason': 'by the resource budget'})
        return assembled['text'], 'pymupdf-raw'
    except Exception as e:
        logger.warning('[PDF] get_text fallback extraction failed: %s', e, exc_info=True)
        return f'[PDF extraction failed: {e}]', 'error'
