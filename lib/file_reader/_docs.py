"""lib/file_reader/_docs.py — PDF, Office, and plain-text extraction (Rust-backed)."""

import base64
import io
import os

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)


def _bom_encoding(data: bytes) -> str:
    return str(_tail_call('file_reader.bom_encoding', {'head_b64': base64.b64encode(data[:4]).decode('ascii')}))


def _read_pdf(path: str, file_size: int) -> str:
    try:
        with open(path, 'rb') as f:
            pdf_bytes = f.read()
    except Exception as exc:
        logger.error('[FileReader] Failed to read PDF %s: %s', path, exc, exc_info=True)
        return f'Error: Failed to read PDF: {exc}'
    try:
        from lib.pdf_parser.text import extract_pdf_text
        text = extract_pdf_text(pdf_bytes)
        hdr = _tail_call('file_reader.format_doc_header', {
            'kind': 'pdf', 'filename': os.path.basename(path), 'file_size': file_size, 'has_text': bool(text),
        })
        return hdr['error'] or f"{hdr['header']}\n\n{text}"
    except Exception as exc:
        logger.error('[FileReader] PDF parsing failed for %s: %s', path, exc, exc_info=True)
        return f'Error: PDF parsing failed: {exc}'


def _read_office(path: str, filename: str, file_size: int) -> str:
    try:
        with open(path, 'rb') as f:
            file_bytes = f.read()
    except Exception as exc:
        logger.error('[FileReader] Failed to read document %s: %s', path, exc, exc_info=True)
        return f'Error: Failed to read document: {exc}'
    try:
        from lib.doc_parser import extract_document_text
        result = extract_document_text(file_bytes, filename)
        text = result.get('text', '')
        hdr = _tail_call('file_reader.format_doc_header', {
            'kind': 'office', 'filename': filename, 'file_size': file_size,
            'has_text': bool(text) and result.get('textLength') != 0,
            'method': result.get('method', '?'), 'warnings': result.get('warnings', []),
        })
        return hdr['error'] or f"{hdr['header']}\n\n{text}"
    except Exception as exc:
        logger.error('[FileReader] Document parsing failed for %s: %s', path, exc, exc_info=True)
        return f'Error: Document parsing failed: {exc}'


def video_reader_hint(head: bytes, filename: str) -> str:
    """Name inspect_video for binary bytes that are a video or audio file, else ''."""
    from lib.video_analysis import AUDIO_EXTS, VIDEO_EXTS, sniff_audio_container, sniff_video_container
    ext = os.path.splitext(filename)[1].lower()
    in_audio, in_video = ext in AUDIO_EXTS, ext in VIDEO_EXTS
    return str(_tail_call('file_reader.video_reader_hint', {
        'ext': ext, 'in_audio_exts': in_audio, 'in_video_exts': in_video,
        'sniff_video': (not in_audio and not in_video) and bool(sniff_video_container(head)),
        'sniff_audio': (not in_audio) and bool(sniff_audio_container(head)),
    }))


def _check_head(head: bytes) -> dict:
    return _tail_call('file_reader.check_binary_head', {'head_b64': base64.b64encode(head[:8192]).decode('ascii')})


def _binary_refusal(head: bytes, filename: str, file_size: int) -> str:
    if not _check_head(head)['is_binary']:
        return ''
    return str(_tail_call('file_reader.format_binary_refusal', {
        'filename': filename, 'file_size': file_size, 'video_hint': video_reader_hint(head, filename),
    }))


def _read_text(path: str, filename: str, file_size: int) -> str:
    try:
        with open(path, 'rb') as f:
            refusal = _binary_refusal(f.read(8192), filename, file_size)
            if refusal:
                return refusal
            f.seek(0)
            data = f.read()
    except Exception as exc:
        logger.error('[FileReader] Failed to read %s: %s', path, exc, exc_info=True)
        return f'Error: Failed to read file: {exc}'
    return render_text_bytes(data, filename, file_size)


def render_text_bytes(data: bytes, filename: str, file_size: int) -> str:
    """Render file bytes exactly as ``_read_text`` renders the file."""
    head = data[:8192]
    chk = _check_head(head)
    if chk['is_binary']:
        return str(_tail_call('file_reader.format_binary_refusal', {
            'filename': filename, 'file_size': file_size, 'video_hint': video_reader_hint(head, filename),
        }))
    text: str | None = None
    for encoding in chk['candidates']:
        try:
            text = io.TextIOWrapper(io.BytesIO(data), encoding=encoding).read()
            break
        except (UnicodeDecodeError, LookupError):
            continue
    if text is None:
        text = io.TextIOWrapper(io.BytesIO(data), encoding='utf-8', errors='replace').read()
    hdr = _tail_call('file_reader.format_doc_header', {
        'kind': 'text', 'filename': filename, 'file_size': file_size, 'has_text': True,
    })
    return f"{hdr['header']}\n\n{text}"
