"""Narrow CPU OCR geometry probe for the scanned-page path (pure-Rust TSV parser)."""

from __future__ import annotations

from dataclasses import dataclass
import os
import shutil
import subprocess

from lib.billing import _rust_bridge

DEFAULT_LANGUAGE = 'eng'

__all__ = [
    'DEFAULT_LANGUAGE',
    'OcrEngineUnavailable',
    'OcrRecognitionError',
    'TextBlock',
    'engine_inventory',
    'recognize_text',
    'recognize_text_blocks',
]


class OcrEngineUnavailable(RuntimeError):
    """No CPU OCR executable is installed or it could not start."""


class OcrRecognitionError(RuntimeError):
    """The OCR executable ran but did not return a usable result."""


@dataclass(frozen=True, slots=True)
class TextBlock:
    """One recognized line with its source-image pixel geometry."""

    text: str
    bbox: tuple[float, float, float, float]
    confidence: float
    page_number: int
    block_number: int
    line_number: int


def _binary() -> str:
    binary = shutil.which('tesseract')
    if not binary:
        raise OcrEngineUnavailable(
            'tesseract binary not found on PATH; install the conda-forge '
            '`tesseract` package (5.x) with its `tessdata` language data')
    return binary


def _run(binary: str, arguments: list[str], *,
         input_bytes: bytes | None = None) -> subprocess.CompletedProcess:
    try:
        return subprocess.run(
            [binary, *arguments],
            input=input_bytes,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=False,
        )
    except OSError as error:
        raise OcrEngineUnavailable(f'tesseract could not start: {error}') from error


def engine_inventory() -> dict:
    """Report the installed OCR binary and language data, or availability."""
    binary = shutil.which('tesseract')
    if not binary:
        return {'available': False, 'binary': None, 'version': '',
                'leptonica': '', 'languages': [], 'tessdataPrefix': ''}
    version_result = _run(binary, ['--version'])
    language_result = _run(binary, ['--list-langs'])
    return _rust_bridge.call('pdf_ocr_parse_inventory', {
        'binary': binary,
        'version_returncode': version_result.returncode,
        'version_stdout': (version_result.stdout or b'').decode('utf-8', 'replace'),
        'langs_stdout': (language_result.stdout or b'').decode('utf-8', 'replace'),
        'tessdata_prefix': os.environ.get('TESSDATA_PREFIX', ''),
    })


def _parse_tsv(encoded: bytes) -> list[TextBlock]:
    rows = _rust_bridge.call('pdf_ocr_parse_tsv', {
        'tsv': encoded.decode('utf-8', 'replace'),
    })
    return [
        TextBlock(
            text=row['text'],
            bbox=tuple(float(v) for v in row['bbox']),
            confidence=float(row['confidence']),
            page_number=int(row['page_number']),
            block_number=int(row['block_number']),
            line_number=int(row['line_number']),
        )
        for row in rows
    ]


def recognize_text_blocks(
    image_bytes: bytes, *, language: str = DEFAULT_LANGUAGE,
) -> list[TextBlock]:
    if not isinstance(image_bytes, (bytes, bytearray)) or not image_bytes:
        raise ValueError('image_bytes must be non-empty encoded image bytes')
    _rust_bridge.call('pdf_ocr_validate_language', {'language': language if isinstance(language, str) else None})
    binary = _binary()
    result = _run(binary, ['stdin', 'stdout', '-l', language, 'tsv'],
                  input_bytes=bytes(image_bytes))
    if result.returncode != 0:
        detail = (result.stderr or b'').decode('utf-8', 'replace').strip()
        raise OcrRecognitionError(
            f'tesseract exited {result.returncode}: {detail[:2_000]}')
    return _parse_tsv(result.stdout or b'')


def recognize_text(image_bytes: bytes, *,
                   language: str = DEFAULT_LANGUAGE) -> str:
    return '\n'.join(
        block.text for block in recognize_text_blocks(image_bytes, language=language))
