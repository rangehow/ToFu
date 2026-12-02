"""Per-page born-digital vs scanned detection for PDF translation (pure-Rust classifier)."""

from __future__ import annotations

from dataclasses import dataclass

from lib.billing import _rust_bridge
from lib.pdf_parser._common import HAS_PYMUPDF, PYMUPDF_LOCK

if HAS_PYMUPDF:  # pragma: no cover - resolved in _common
    from lib.pdf_parser._common import pymupdf
else:  # pragma: no cover
    pymupdf = None

BORN_DIGITAL = 'born_digital'
SCANNED = 'scanned'
SCANNED_UNSUPPORTED = 'scanned_unsupported'
EMPTY_SOURCE = 'empty_source'
PAGE_READY = 'ready'
MIN_PAGE_TEXT_CHARS = 50

__all__ = [
    'BORN_DIGITAL',
    'EMPTY_SOURCE',
    'MIN_PAGE_TEXT_CHARS',
    'PAGE_READY',
    'PageSource',
    'PageTranslationRefused',
    'PageRouting',
    'SCANNED',
    'SCANNED_UNSUPPORTED',
    'ScannedPageUnsupported',
    'classify_page_text',
    'classify_structure',
    'extract_page_sources',
    'require_translation_text',
    'route_pages',
]


@dataclass(frozen=True, slots=True)
class PageSource:
    page_index: int
    kind: str
    text_chars: int
    text_blocks: int
    text_coverage: float
    reason: str

    @property
    def is_born_digital(self) -> bool:
        return self.kind == BORN_DIGITAL

    @property
    def status(self) -> str:
        return PAGE_READY if self.is_born_digital else SCANNED_UNSUPPORTED


class PageTranslationRefused(RuntimeError):
    def __init__(self, page_index: int, status: str, reason: str) -> None:
        super().__init__(f'page {page_index + 1}: {reason}')
        self.page_index = page_index
        self.status = status
        self.reason = reason


class ScannedPageUnsupported(PageTranslationRefused):
    def __init__(self, page_index: int, reason: str) -> None:
        super().__init__(page_index, SCANNED_UNSUPPORTED, reason)


def _source_from_dict(d: dict) -> PageSource:
    return PageSource(
        int(d['page_index']), str(d['kind']), int(d['text_chars']),
        int(d['text_blocks']), float(d['text_coverage']), str(d['reason']),
    )


def _source_to_dict(p: PageSource) -> dict:
    return {
        'page_index': p.page_index, 'kind': p.kind, 'text_chars': p.text_chars,
        'text_blocks': p.text_blocks, 'text_coverage': p.text_coverage, 'reason': p.reason,
    }


@dataclass(frozen=True, slots=True)
class PageRouting:
    pages: tuple[PageSource, ...]
    born_digital_pages: tuple[int, ...]
    scanned_pages: tuple[int, ...]

    @property
    def status(self) -> str:
        return SCANNED_UNSUPPORTED if self.scanned_pages else PAGE_READY

    def report(self) -> dict:
        return _rust_bridge.call('pdf_routing_report', {
            'pages': [_source_to_dict(p) for p in self.pages],
            'born_digital_pages': list(self.born_digital_pages),
            'scanned_pages': list(self.scanned_pages),
        })


def classify_page_text(
    page_index: int,
    text: str,
    *,
    text_blocks: int | None = None,
    text_coverage: float = 0.0,
) -> PageSource:
    if isinstance(page_index, bool) or not isinstance(page_index, int) or page_index < 0:
        raise ValueError('page_index must be a non-negative integer')
    if not isinstance(text, str):
        raise TypeError('text must be the extractor string for this page')
    res = _rust_bridge.call('pdf_classify_page_text', {
        'page_index': page_index,
        'text': text,
        'text_blocks': None if text_blocks is None else int(text_blocks),
        'text_coverage': float(text_coverage),
    })
    return _source_from_dict(res)


def extract_page_sources(pdf_bytes: bytes) -> tuple[PageSource, ...]:
    if pymupdf is None:
        raise RuntimeError('PyMuPDF is unavailable; page-source detection cannot run')
    raw_pages = []
    with PYMUPDF_LOCK:
        document = pymupdf.open(stream=pdf_bytes, filetype='pdf')
        try:
            for index in range(document.page_count):
                page = document[index]
                raw_pages.append({
                    'page_index': index,
                    'width': float(page.rect.width),
                    'height': float(page.rect.height),
                    'text': page.get_text() or '',
                    'blocks': [list(b) for b in (page.get_text('blocks') or [])],
                })
        finally:
            document.close()
    items = _rust_bridge.call('pdf_classify_page_blocks', {'pages': raw_pages}, sanitize=True)
    return tuple(_source_from_dict(d) for d in items)


def classify_structure(structure: dict) -> PageRouting:
    res = _rust_bridge.call('pdf_classify_structure', {'structure': structure}, sanitize=True)
    return PageRouting(
        tuple(_source_from_dict(d) for d in res['pages']),
        tuple(int(i) for i in res['born_digital_pages']),
        tuple(int(i) for i in res['scanned_pages']),
    )


def route_pages(pages: tuple[PageSource, ...] | list[PageSource]) -> PageRouting:
    res = _rust_bridge.call('pdf_route_pages', {'pages': [_source_to_dict(p) for p in pages]})
    return PageRouting(
        tuple(_source_from_dict(d) for d in res['pages']),
        tuple(int(i) for i in res['born_digital_pages']),
        tuple(int(i) for i in res['scanned_pages']),
    )


def require_translation_text(page: PageSource, text: str) -> str:
    res = _rust_bridge.call('pdf_require_translation_text', {
        'is_born_digital': page.is_born_digital,
        'page_index': page.page_index,
        'text': text if isinstance(text, str) else None,
    })
    if not res['ok']:
        if res['error_kind'] == 'scanned':
            raise ScannedPageUnsupported(int(res['page_index']), res['reason'])
        raise PageTranslationRefused(int(res['page_index']), res['status'], res['reason'])
    return res['text']
