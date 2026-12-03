"""tofu_search.fetch.pdf_extract — Lazy PDF text extraction (budget/collection in Rust)."""

import io
import threading

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.log import get_logger

logger = get_logger(__name__)
__all__ = ['PDFExtractionError', 'extract_pdf_text']

MAX_PDF_BYTES = 100 * 1024 * 1024
_pymupdf = _pymupdf4llm = _pypdf = _pymupdf_rag = None
_dependencies_loaded = _pymupdf_rag_tried = False
_dependency_lock = threading.Lock()


class PDFExtractionError(RuntimeError):
    """PDF capability or extraction failure, never extracted source text."""


def _load_pdf_dependencies():
    global _pymupdf, _pymupdf4llm, _pypdf, _dependencies_loaded
    if _dependencies_loaded:
        return
    with _dependency_lock:
        if _dependencies_loaded:
            return
        try:
            import pymupdf as core
            _pymupdf = core
        except (ImportError, OSError) as exc:
            logger.debug('PDF core unavailable: %s', exc)
        if _pymupdf is not None:
            try:
                import pymupdf4llm as rich
                _pymupdf4llm = rich
            except (ImportError, OSError) as exc:
                logger.debug('Rich PDF extraction unavailable: %s', exc)
        else:
            try:
                import pypdf as pure
                _pypdf = pure
            except ImportError as exc:
                logger.debug('Base PDF reader unavailable: %s', exc)
        _dependencies_loaded = True


def __getattr__(name):
    if name not in ('pymupdf', 'pymupdf4llm', 'HAS_PYMUPDF', 'HAS_PYMUPDF4LLM'):
        raise AttributeError(name)
    _load_pdf_dependencies()
    return {'pymupdf': _pymupdf, 'pymupdf4llm': _pymupdf4llm,
            'HAS_PYMUPDF': _pymupdf is not None, 'HAS_PYMUPDF4LLM': _pymupdf4llm is not None}[name]


def _to_markdown_classic(md_doc, **kw):
    global _pymupdf_rag, _pymupdf_rag_tried
    if not _pymupdf_rag_tried:
        _pymupdf_rag_tried = True
        try:
            from pymupdf4llm.helpers import pymupdf_rag as _rag
            _pymupdf_rag = _rag
        except Exception as e:
            logger.debug('pymupdf_rag unavailable: %s', e)
    return _pymupdf_rag.to_markdown(md_doc, **kw) if _pymupdf_rag is not None else _pymupdf4llm.to_markdown(md_doc, **kw)


def _collect_page_text(pages, max_chars, page_count, separator):
    limit = int(max_chars or 0)
    selected, used = [], 0
    for index, page in enumerate(pages):
        text = str(page or '')
        selected.append(text)
        boundary = separator if index else ''
        piece = boundary + text
        remaining = limit - used if limit > 0 else len(piece)
        used += len(piece[:max(0, remaining)])
        if len(piece[:max(0, remaining)]) < len(piece):
            break
        if limit > 0 and used >= limit and index + 1 < page_count:
            break
    try:
        return _rb.call('fetch_ops', {
            'action': 'collect_pdf_pages',
            'pages': selected,
            'max_chars': int(max_chars or 0),
            'page_count': int(page_count),
            'separator': str(separator),
        })
    except ValueError as err:
        raise PDFExtractionError(str(err)) from None


def _extract_pypdf(pdf_bytes, max_chars):
    if _pypdf is None:
        raise PDFExtractionError('PDF extraction unavailable: install tofu-search with its pypdf dependency.')
    try:
        with io.BytesIO(pdf_bytes) as stream:
            doc = _pypdf.PdfReader(stream)
            try:
                return _collect_page_text((p.extract_text() or '' for p in doc.pages), max_chars, len(doc.pages), '\n\n')
            finally:
                doc.close()
    except PDFExtractionError:
        raise
    except Exception as exc:
        raise PDFExtractionError('PDF extraction failed: the document could not be parsed.') from exc


def extract_pdf_text(pdf_bytes: bytes, max_chars: int = 0, url: str = '') -> str:
    if len(pdf_bytes) > MAX_PDF_BYTES:
        raise PDFExtractionError(f'PDF exceeds the extraction size limit ({MAX_PDF_BYTES:,} bytes).')
    _load_pdf_dependencies()
    if _pymupdf is None:
        return _extract_pypdf(pdf_bytes, max_chars)
    if _pymupdf4llm is not None:
        try:
            md_doc = _pymupdf.open(stream=pdf_bytes, filetype='pdf')
            try:
                n = len(md_doc)
                chunks = _to_markdown_classic(md_doc, page_chunks=True, show_progress=False, table_strategy='lines')
            finally:
                md_doc.close()
            pages = (c.get('text', '') if isinstance(c, dict) else str(c) for c in chunks)
            return _collect_page_text(pages, max_chars, n, '\n\n---\n\n')
        except Exception as e:
            logger.warning('pymupdf4llm failed, falling back to raw: %s', e, exc_info=True)
    try:
        doc = _pymupdf.open(stream=pdf_bytes, filetype='pdf')
        try:
            return _collect_page_text((page.get_text() for page in doc), max_chars, len(doc), '\n\n')
        finally:
            doc.close()
    except PDFExtractionError:
        raise
    except Exception as e:
        logger.warning('[PDF] extraction failed for %s: %s', url[:80] if url else '?', e, exc_info=True)
        raise PDFExtractionError('PDF extraction failed: the document could not be parsed.') from e
