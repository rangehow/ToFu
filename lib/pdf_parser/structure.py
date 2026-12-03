"""Pure-CPU structural model of a born-digital PDF (pure-Rust structural engine)."""

from __future__ import annotations

from lib.billing import _rust_bridge

try:
    import pymupdf
except ImportError as exc:  # pragma: no cover - environment guard
    raise RuntimeError(
        "lib.pdf_parser.structure requires the PyMuPDF package 'pymupdf'; "
        "it is declared in requirements.txt. Refusing to install it implicitly."
    ) from exc


def _collect_raw_page(doc, page_number: int) -> dict:
    page = doc[page_number]
    width, height = float(page.rect.width), float(page.rect.height)
    raw = page.get_text('rawdict')
    lines = []
    for raw_block in raw.get('blocks', []):
        if raw_block.get('type', 0) != 0:
            continue
        for raw_line in raw_block.get('lines', []):
            spans = []
            for raw_span in raw_line.get('spans', []):
                text = ''.join(char.get('c', '') for char in raw_span.get('chars', []))
                if not text:
                    continue
                spans.append({
                    'text': text,
                    'bbox': [float(v) for v in raw_span['bbox']],
                    'font': raw_span.get('font', '') or '',
                    'size': float(raw_span.get('size', 0.0)),
                    'flags': int(raw_span.get('flags', 0) or 0),
                })
            if spans:
                lines.append({'spans': spans})
    tables = []
    try:
        finder = page.find_tables()
        for table in finder.tables:
            rows = [
                [[float(v) for v in cell] if cell is not None else None for cell in row.cells]
                for row in table.rows
            ]
            tables.append({'bbox': [float(v) for v in table.bbox], 'rows': rows})
    except Exception:
        pass
    images = []
    try:
        for info in page.get_image_info(xrefs=True):
            bb = info.get('bbox')
            if bb and len(bb) == 4:
                images.append([float(v) for v in bb])
    except Exception:
        pass
    return {
        'page_number': page_number,
        'width': width,
        'height': height,
        'lines': lines,
        'tables': tables,
        'images': images,
    }


def extract_pdf_structure(pdf_bytes: bytes | bytearray | memoryview) -> dict:
    """Extract the ordered structural model of a born-digital PDF."""
    try:
        doc = pymupdf.open(stream=bytes(pdf_bytes), filetype='pdf')
    except Exception as exc:
        raise ValueError(f'not a readable PDF: {exc}') from exc
    if doc.needs_pass:
        doc.close()
        raise ValueError('password-protected PDFs are not supported')
    try:
        raw_pages = [_collect_raw_page(doc, idx) for idx in range(doc.page_count)]
    finally:
        doc.close()
    return _rust_bridge.call('pdf_extract_structure', {'pages': raw_pages})
