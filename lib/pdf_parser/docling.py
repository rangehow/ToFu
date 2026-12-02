"""lib/pdf_parser/docling.py — Optional layout-aware PDF parsing via IBM Docling."""

import io
import os
import threading
import time as _time

from lib.log import get_logger
from lib.pdf_parser._common import HAS_DOCLING

logger = get_logger(__name__)
__all__ = ['extract_pdf_text_docling', 'is_available']

_converter = None
_converter_lock = threading.Lock()
_warned_missing = False


def _allowed_cpu_count() -> int:
    try:
        return max(1, len(os.sched_getaffinity(0)))  # type: ignore[attr-defined]
    except (AttributeError, OSError):
        return max(1, os.cpu_count() or 1)


def _docling_thread_count() -> int:
    override = os.environ.get('TOFU_DOCLING_THREADS', '').strip()
    if override:
        try:
            n = int(override)
            if n > 0:
                return n
        except ValueError:
            pass
    return _allowed_cpu_count()


def is_available() -> bool:
    return HAS_DOCLING


def _warn_missing_once() -> None:
    global _warned_missing
    if not _warned_missing:
        _warned_missing = True
        logger.info("[PDF/Docling] mode='structured' requested but docling is not installed; falling back to pymupdf4llm.")


def _get_converter():
    global _converter
    if _converter is not None:
        return _converter
    if not HAS_DOCLING:
        _warn_missing_once()
        return None
    with _converter_lock:
        if _converter is not None:
            return _converter
        try:
            from lib.onnx_thread_guard import install_onnx_thread_guard
            install_onnx_thread_guard()
            from docling.document_converter import DocumentConverter
            num_threads = _docling_thread_count()
            try:
                from docling.datamodel.accelerator_options import AcceleratorDevice, AcceleratorOptions
                from docling.datamodel.base_models import InputFormat
                from docling.datamodel.pipeline_options import PdfPipelineOptions
                from docling.document_converter import PdfFormatOption
                opts = PdfPipelineOptions()
                opts.accelerator_options = AcceleratorOptions(num_threads=num_threads, device=AcceleratorDevice.AUTO)
                _converter = DocumentConverter(format_options={InputFormat.PDF: PdfFormatOption(pipeline_options=opts)})
            except ImportError:
                _converter = DocumentConverter()
        except Exception as e:
            logger.warning('[PDF/Docling] Converter init failed: %s', e, exc_info=True)
            _converter = None
            return None
    return _converter


def extract_pdf_text_docling(pdf_bytes: bytes, *, max_chars: int = 0, url: str = '', progress_callback=None) -> str | None:
    converter = _get_converter()
    if converter is None:
        return None
    try:
        from docling.datamodel.base_models import DocumentStream
    except ImportError:
        return None
    t0 = _time.time()
    try:
        stream = DocumentStream(name=url or 'document.pdf', stream=io.BytesIO(pdf_bytes))
        if progress_callback:
            try:
                progress_callback(0, 1)
            except Exception:
                pass
        doc = getattr(converter.convert(stream), 'document', None)
        if doc is None:
            return None
        try:
            total_pages = max(1, len(doc.pages)) if hasattr(doc, 'pages') else 1
        except (TypeError, AttributeError):
            total_pages = 1
        md = doc.export_to_markdown()
        if not isinstance(md, str):
            md = str(md or '')
        if max_chars > 0 and len(md) > max_chars:
            marker = f'\n[…truncated at {max_chars:,} chars]'
            md = md[:max(0, max_chars - len(marker))] + marker[:max_chars]
        if progress_callback:
            try:
                progress_callback(total_pages, total_pages)
            except Exception:
                pass
        logger.info('[PDF/Docling] OK: %d pages, %s chars, %.1fs', total_pages, f'{len(md):,}', _time.time() - t0)
        return md
    except Exception as e:
        logger.warning('[PDF/Docling] convert failed for %s: %s', url[:80] if url else '?', e, exc_info=True)
        return None
