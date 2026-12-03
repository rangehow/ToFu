"""Server-side PDF rendering via Playwright pool with Rust HTML/CSS assembly."""

from __future__ import annotations

from concurrent.futures import TimeoutError as FutureTimeout
import time
from typing import Any

from lib.error_envelope._rust_bridge import call as _call, register_error_type
from lib.log import get_logger
from .markdown_view import render_markdown_html

logger = get_logger(__name__)
_PDF_RENDER_TIMEOUT_SECS = 30


class PdfRenderError(RuntimeError):
    """Raised when PDF rendering fails (Playwright down, oversize, etc.)."""


register_error_type('PdfRenderError', lambda _r, msg: PdfRenderError(msg))


def _wrap_html(body: str, title: str = '') -> str:
    return _call('art_pdf_wrap_html', {'body': body or '', 'title': title or ''})


def _strip_scripts(html: str) -> str:
    return _call('art_pdf_strip_scripts', {'html': html or ''})


def _build_print_html(artifact: dict[str, Any]) -> str:
    fmt, content = artifact.get('format') or '', artifact.get('content') or ''
    key = 'rendered_markdown' if fmt == 'markdown' else 'content'
    val = render_markdown_html(content) if fmt == 'markdown' else content
    return _call('art_pdf_build_print_html', {'format': fmt, 'title': artifact.get('title') or '', key: val})


def render_artifact_pdf(artifact_id: str) -> bytes:
    from lib.artifacts import get_artifact
    artifact = get_artifact(artifact_id)
    t0, print_html = time.monotonic(), _build_print_html(artifact)
    logger.info('[ArtifactsPDF] render start id=%s format=%s wrapped_size=%d', artifact_id[:8], artifact['format'], len(print_html))
    try:
        from lib.search.search_runtime import prepare_search_dependency_import
        prepare_search_dependency_import()
        from tofu_search import get_playwright_pool
        pw_pool = get_playwright_pool()
    except Exception as exc:
        raise PdfRenderError(f'Playwright pool unavailable: {exc}') from exc
    if not pw_pool.ensure_ready():
        raise PdfRenderError('Playwright thread not ready (chromium binary missing or launch failed — see logs).')
    call = pw_pool.submit_task('pdf_render', {'html': print_html, 'title': artifact.get('title') or ''})
    try:
        result = call.result(timeout=_PDF_RENDER_TIMEOUT_SECS + 5)
    except FutureTimeout as exc:
        call.cancel_and_join()
        logger.warning('[ArtifactsPDF] render timeout id=%s', artifact_id[:8])
        raise PdfRenderError('PDF render worker timed out') from exc
    is_bytes = isinstance(result, (bytes, bytearray))
    err_text = result.get('error') if isinstance(result, dict) else None
    try:
        _call('art_pdf_validate_result', {'is_bytes': is_bytes, 'byte_len': len(result) if is_bytes else 0, 'error': str(err_text) if err_text else None})
    except PdfRenderError as exc:
        logger.warning('[ArtifactsPDF] %s id=%s', exc, artifact_id[:8])
        raise
    logger.info('[ArtifactsPDF] render ok id=%s bytes=%d elapsed=%.2fs', artifact_id[:8], len(result), time.monotonic() - t0)
    return bytes(result)
