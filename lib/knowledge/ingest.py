"""Format sniffing and robust extraction for local knowledge documents."""

from __future__ import annotations

import os
import sys
from collections.abc import Callable

from lib.log import get_logger

from . import _rust_bridge
from .asset_spool import OwnedAssetSequence, close_extracted_assets
from .assets import (
    IMAGE_EXTENSIONS,
    KnowledgeImageError,
    _extract_pdf_assets_without_admission,
    extract_package_assets,
    standalone_image,
)
from .resource_policy import resolve_knowledge_visual_budget

logger = get_logger(__name__)
HtmlProjector = Callable[[str], str]

PLAIN_EXTENSIONS = (
    '.txt', '.md', '.markdown', '.csv', '.tsv', '.json', '.jsonl',
    '.xml', '.html', '.htm', '.yaml', '.yml', '.toml', '.ini', '.cfg',
    '.rst', '.log', '.tex', '.bib', '.srt', '.vtt', '.sql',
    '.py', '.js', '.ts', '.java', '.c', '.cpp', '.h', '.hpp', '.go',
    '.rs', '.rb', '.php', '.sh', '.bash', '.zsh', '.css', '.scss',
    '.less', '.r', '.m', '.swift',
)
OFFICE_EXTENSIONS = ('.pdf', '.doc', '.docx', '.xls', '.xlsx', '.ppt', '.pptx')
PORTABLE_EXTENSIONS = ('.rtf', '.eml', '.odt', '.ods', '.odp', '.epub')
SUPPORTED_EXTENSIONS = (
    OFFICE_EXTENSIONS + PLAIN_EXTENSIONS + PORTABLE_EXTENSIONS + IMAGE_EXTENSIONS
)
_HTML_EXTENSIONS = {'.html', '.htm'}
_OPEN_DOCUMENT_EXTENSIONS = {'.odt', '.ods', '.odp'}


class KnowledgeIngestError(ValueError):
    """A user-facing, per-document ingestion failure."""


def detect_kind(raw: bytes, filename: str) -> str:
    """Return a canonical extension, preferring bytes over a misleading name."""
    return _rust_bridge.call_with_bytes(
        'knowledge_detect_kind', raw, {'filename': filename or ''})


def _decode_text(raw: bytes, filename: str, limit: int) -> tuple[str, list[str]]:
    from lib.doc_parser._plain import _extract_plaintext
    result = _extract_plaintext(raw, filename, limit)
    return str(result.get('text') or ''), [
        str(item) for item in (result.get('warnings') or [])]


def _html_to_text(value: str) -> str:
    """Turn HTML into readable, structure-preserving text without scripts."""
    try:
        from .html_text import extract_html_text
        return extract_html_text(value)
    except Exception as exc:
        logger.debug('[Knowledge] HTML cleanup failed; using text fallback: %s', exc)
        return _rust_bridge.call('knowledge_html_fallback_text', {'html': value or ''})


def _extract_rtf(raw: bytes, limit: int) -> dict:
    return _rust_bridge.call_with_bytes('knowledge_extract_rtf', raw, {'limit': limit})


def _open_document_text(raw: bytes, kind: str, limit: int) -> dict:
    return _rust_bridge.call_with_bytes(
        'knowledge_open_document_text', raw, {'kind': kind, 'limit': limit})


def _delimited_text(raw: bytes, filename: str, kind: str, limit: int) -> dict:
    return _rust_bridge.call_with_bytes(
        'knowledge_delimited_text', raw, {'filename': filename, 'kind': kind, 'limit': limit})


def _strip_repeated_pdf_margins(text: str) -> str:
    return _rust_bridge.call('knowledge_strip_repeated_pdf_margins', {'text': text or ''})


def _epub_text(raw: bytes, limit: int, *, html_projector: HtmlProjector | None = None) -> dict:
    """Read EPUB chapters in spine order, falling back to archive order."""
    extracted = _rust_bridge.call_with_bytes(
        'knowledge_epub_extract_chapters', raw, {'limit': limit})
    warnings = list(extracted.get('warnings') or [])
    parts: list[str] = []
    used_chars = 0
    for chapter in extracted.get('chapters') or []:
        warnings.extend(chapter.get('warnings') or [])
        cleaned = _project_html(
            str(chapter['html'])[:max(1, limit - used_chars)], html_projector)
        if cleaned:
            rendered = f'## Chapter {chapter["index"]}\n\n{cleaned}'
            parts.append(rendered)
            used_chars += len(rendered) + 2
        if used_chars >= limit:
            warnings.append(f'EPUB text was truncated to {limit:,} characters')
            break
    return {
        'text': '\n\n'.join(parts)[:limit],
        'kind': '.epub',
        'method': 'epub-local',
        'warnings': list(dict.fromkeys(warnings)),
        'pages': len(parts),
    }


def _email_text(raw: bytes, limit: int, *, depth: int,
                html_projector: HtmlProjector | None = None) -> dict:
    """Extract an RFC email body and searchable text attachments locally."""
    from email import policy
    from email.parser import BytesParser
    try:
        message = BytesParser(policy=policy.default).parsebytes(raw)
    except Exception as exc:
        raise KnowledgeIngestError(f'Invalid email message: {exc}') from exc
    parts = [
        f'Subject: {message.get("subject", "")}',
        f'From: {message.get("from", "")}',
        f'To: {message.get("to", "")}',
        f'Date: {message.get("date", "")}',
    ]
    warnings: list[str] = []
    body = message.get_body(preferencelist=('plain', 'html'))
    if body is not None:
        try:
            content = body.get_content()
        except (LookupError, UnicodeDecodeError):
            payload = body.get_payload(decode=True) or b''
            content, decode_warnings = _decode_text(payload, 'message.txt', limit)
            warnings.extend(decode_warnings)
        if body.get_content_type() == 'text/html':
            content = _project_html(str(content), html_projector)
        parts.extend(('', str(content).strip()))
    used_chars = sum(len(item) + 1 for item in parts)
    assets = OwnedAssetSequence()
    for attachment_index, attachment in enumerate(message.iter_attachments(), 1):
        name = attachment.get_filename() or ''
        payload = attachment.get_payload(decode=True) or b''
        if not name or not payload:
            continue
        if attachment_index > 50:
            warnings.append('Email attachment safety limit reached (50 files)')
            break
        if depth >= 2:
            warnings.append(
                f'Attachment {name} was skipped at the nested-email safety limit')
            continue
        if used_chars >= limit:
            warnings.append('Some email attachments were skipped after the text limit')
            break
        parsed = None
        try:
            options = {'html_projector': html_projector} if html_projector is not None else {}
            parsed = extract(payload, name, _depth=depth + 1, **options)
            heading = f'## Attachment: {name}'
            remaining = max(0, limit - used_chars - len(heading) - 2)
            parsed_text = str(parsed['text'])
            attachment_text = parsed_text[:remaining]
            parts.extend(('', heading, attachment_text))
            used_chars += len(heading) + len(attachment_text) + 2
            if len(parsed_text) > remaining:
                warnings.append(
                    f'Attachment {name} was truncated at the email text limit')
            warnings.extend(parsed.get('warnings') or [])
            for asset in parsed.get('assets') or []:
                contextual = dict(asset)
                caption = str(contextual.get('caption') or '').strip()
                contextual['caption'] = (
                    f'Attachment {name}: {caption}' if caption
                    else f'Attachment: {name}')
                assets.append(contextual)
        except KnowledgeIngestError as exc:
            warnings.append(f'Attachment {name} was skipped: {exc}')
        except BaseException:
            assets.close()
            raise
        finally:
            if parsed is not None:
                close_extracted_assets(parsed)
    return {'text': '\n'.join(parts)[:limit].strip(), 'kind': '.eml',
            'method': 'email-local', 'warnings': warnings, 'pages': 0,
            'assets': assets}


def _ocr_scanned_pdf(
    raw: bytes, page_limit: int | None, max_chars: int,
) -> tuple[str, list[str]]:
    """Best-effort local OCR through PyMuPDF/Tesseract; never required."""
    from .ocr import recognize_pdf
    try:
        return recognize_pdf(raw, page_limit=page_limit, max_chars=max_chars)
    except Exception as exc:
        logger.info('[Knowledge] local PDF OCR unavailable: %s', exc)
        return '', ['Scanned PDF OCR was unavailable; image-only pages may be missing']


def _extract_admitted_pdf(raw: bytes, kind: str, limit: int) -> dict:
    """Run every local knowledge PDF phase under one aggregate lease."""
    from lib.pdf_parser.text import (
        _extract_pdf_text_with_meta_without_admission,
        validate_pdf_bytes,
    )

    ok, pages, error = validate_pdf_bytes(raw)
    if not ok:
        raise KnowledgeIngestError(f'Invalid PDF: {error}')
    text, method = _extract_pdf_text_with_meta_without_admission(
        raw, max_chars=limit, mode='rich')
    text = text or ''
    warnings: list[str] = []
    visual_budget = resolve_knowledge_visual_budget()
    scanned = _rust_bridge.call('knowledge_pdf_is_scanned', {'text': text, 'pages': pages})
    if scanned['is_scanned']:
        ocr, ocr_warnings = _ocr_scanned_pdf(raw, None, limit)
        warnings.extend(ocr_warnings)
        if len(ocr.strip()) > scanned['visible_len']:
            text, method = ocr, 'pymupdf-ocr'
    if text and method != 'pymupdf-ocr':
        text = _strip_repeated_pdf_margins(text)
    assets, visual_warnings = _extract_pdf_assets_without_admission(
        raw, _budget=visual_budget)
    try:
        warnings.extend(visual_warnings)
        if method == 'pymupdf-ocr' and text:
            page_sections = _rust_bridge.call('knowledge_pdf_ocr_sections', {'text': text})
            for asset_index, asset in enumerate(assets):
                if asset.get('kind') == 'page':
                    asset['ocr_text'] = page_sections.get(
                        str(int(asset.get('page') or 0)), asset.get('ocr_text') or '')
                    if isinstance(assets, OwnedAssetSequence):
                        assets.update_metadata(asset_index, ocr_text=asset['ocr_text'])
        if (not text.strip() or method == 'error') and not assets:
            raise KnowledgeIngestError(
                'No searchable text could be extracted from this PDF')
        if not text.strip() or method == 'error':
            text, method = '', 'pdf-visual-local'
        return {'text': text[:limit], 'kind': kind, 'method': method,
                'warnings': warnings, 'pages': pages, 'assets': assets}
    except BaseException:
        close_extracted_assets({'assets': assets})
        raise


def _project_html(value: str, projector: HtmlProjector | None) -> str:
    """Explicit projector errors propagate; the default owns its legacy fallback."""
    if projector is None:
        return _html_to_text(value)
    result = projector(value)
    if type(result) is not str:
        raise TypeError('HTML projector must return a string')
    return result


def extract(
    raw: bytes,
    filename: str,
    *,
    _depth: int = 0,
    _pdf_already_admitted: bool = False,
    _defer_image_ocr: bool = False,
    html_projector: HtmlProjector | None = None,
) -> dict:
    """Extract text/provenance, borrowing an optional caller-owned HTML projector."""
    if html_projector is not None and not callable(html_projector):
        raise TypeError('html_projector must be callable or None')
    kind = detect_kind(raw, filename)
    limit = sys.maxsize
    canonical_name = (os.path.splitext(filename or 'document')[0] or 'document') + kind

    if kind in IMAGE_EXTENSIONS:
        try:
            asset = standalone_image(raw, filename, ocr=not _defer_image_ocr)
        except KnowledgeImageError as exc:
            raise KnowledgeIngestError(str(exc)) from exc
        return {
            'text': '', 'kind': kind,
            'method': 'image-local-ocr' if asset.get('ocr_text') else 'image-local',
            'warnings': [], 'pages': 0, 'assets': [asset],
        }
    if kind == '.pdf':
        if _pdf_already_admitted:
            return _extract_admitted_pdf(raw, kind, limit)
        from lib.pdf_parser.admission import CLASSIC_PDF_ADMISSION
        lease = CLASSIC_PDF_ADMISSION.reserve()
        try:
            return _extract_admitted_pdf(raw, kind, limit)
        finally:
            lease.release()
    def _require(result: dict, empty_msg: str, *, with_assets: bool = False) -> dict:
        if not result['text'].strip():
            raise KnowledgeIngestError(empty_msg)
        if with_assets:
            assets, visual_warnings = extract_package_assets(raw)
            result['assets'] = assets
            result['warnings'].extend(visual_warnings)
        return result

    if kind == '.rtf':
        return _require(_extract_rtf(raw, limit), 'No searchable text could be extracted from this RTF')
    if kind == '.eml':
        return _require(
            _email_text(raw, limit, depth=_depth, html_projector=html_projector),
            'No searchable text could be extracted from this email')
    if kind in _OPEN_DOCUMENT_EXTENSIONS:
        return _require(
            _open_document_text(raw, kind, limit),
            'No searchable text could be extracted from this OpenDocument file', with_assets=True)
    if kind == '.epub':
        return _require(
            _epub_text(raw, limit, html_projector=html_projector),
            'No searchable text could be extracted from this EPUB', with_assets=True)
    if kind in _HTML_EXTENSIONS:
        text, warnings = _decode_text(raw, canonical_name, limit)
        text = _project_html(text, html_projector)[:limit]
        return _require(
            {'text': text, 'kind': kind, 'method': 'html-local', 'warnings': warnings, 'pages': 1},
            'No searchable text could be extracted from this HTML')
    if kind in ('.csv', '.tsv'):
        return _require(
            _delimited_text(raw, canonical_name, kind, limit),
            'No searchable table content could be extracted')

    from lib.doc_parser import extract_document_text
    result = extract_document_text(raw, canonical_name, max_chars=limit, robust=True)
    text = str(result.get('text') or '')
    pre = _rust_bridge.call('knowledge_ingest_finalize_doc_parser', {
        'stage': 'pre_assets', 'kind': kind, 'text': text,
        'method': str(result.get('method') or 'text'),
        'warnings': list(result.get('warnings') or []),
    })
    assets: list[dict] = []
    visual_warnings: list[str] = []
    if pre['extract_assets']:
        assets, visual_warnings = extract_package_assets(raw)
    try:
        finalized = _rust_bridge.call('knowledge_ingest_finalize_doc_parser', {
            'stage': 'post_assets', 'kind': kind, 'text': text,
            'method': pre['method'], 'warnings': pre['warnings'],
            'visual_warnings': visual_warnings, 'has_assets': bool(assets),
            'total_pages': int(result.get('totalPages') or 0),
        })
    except KnowledgeIngestError:
        close_extracted_assets({'assets': assets})
        raise
    finalized['assets'] = assets
    return finalized


__all__ = [
    'IMAGE_EXTENSIONS', 'KnowledgeIngestError', 'OFFICE_EXTENSIONS', 'PLAIN_EXTENSIONS',
    'PORTABLE_EXTENSIONS', 'SUPPORTED_EXTENSIONS', 'detect_kind', 'extract',
]
