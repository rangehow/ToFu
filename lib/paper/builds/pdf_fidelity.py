"""Fixture-checkable PDF fidelity gate for born-digital documents — Rust-backed single path."""
from __future__ import annotations

import argparse
import hashlib
import json
import sys
from pathlib import Path

from lib.paper._rust_bridge import call as _rust_call, sanitize_json

try:  # PyMuPDF >= 1.24.3, with the legacy module name as a fallback.
    import pymupdf
except ImportError:  # pragma: no cover - the test extra always installs PyMuPDF
    try:
        import fitz as pymupdf  # type: ignore[no-redef]
    except ImportError:  # pragma: no cover
        pymupdf = None  # type: ignore[assignment]

REPORT_SCHEMA = 'tofu.pdf-fidelity/v1'

MODES = ('reproduction', 'translation')

TOLERANCES = {
    'block_iou': 0.85,
    'figure_table_iou': 0.999,
    'page_size_pt': 0.01,
    'overlap_ratio': 0.02,
    'reserved_overlap_pt2': 1.0,
    'column_gutter_min_pt': 8.0,
    'column_gutter_page_fraction': 0.012,
}

CHECK_NAMES = (
    'page_count', 'page_size', 'columns', 'reading_order', 'block_bbox_iou',
    'figure_table_bbox_exact', 'text_presence', 'font_family',
    'reserved_regions',
)

TRANSLATION_CHECK_NAMES = (
    'page_count', 'page_size', 'columns', 'reading_order',
    'figure_table_bbox_exact', 'non_translated_bbox',
    'translated_block_placement', 'target_presence', 'refused_text_present',
    'translation_manifest', 'font_family',
)

TRANSLATION_TOLERANCES = {
    'column_band_pt': 1.0,
}

_TRANSLATION_STATUSES = ('translated', 'preserved', 'refused', 'fixed')


def _open_pdf(value):
    if pymupdf is None:
        raise RuntimeError('PyMuPDF is required for the PDF fidelity gate')
    if isinstance(value, (bytes, bytearray)):
        return pymupdf.open(stream=bytes(value), filetype='pdf')
    return pymupdf.open(value)


def _sha256(value) -> str:
    if isinstance(value, (bytes, bytearray)):
        return hashlib.sha256(value).hexdigest()
    digest = hashlib.sha256()
    with open(value, 'rb') as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b''):
            digest.update(chunk)
    return digest.hexdigest()


def _norm_text(text: str) -> str:
    return _rust_call('pdf_fidelity_norm_text', {'text': text or ''})


def _family(font: str) -> str:
    """Family name with subset prefix and weight/slant style removed."""
    return _rust_call('pdf_fidelity_family', {'font': font or ''})


def _family_key(font: str) -> str:
    """Comparison key tolerant of PostScript spelling vs a human family name."""
    return _rust_call('pdf_fidelity_family_key', {'font': font or ''})


def _extract_page_payload(page) -> dict:
    """Extract JSON-serializable geometry/text/tables from one PyMuPDF page."""
    raw_tables = []
    try:
        tables = page.find_tables(strategy='lines').tables
    except Exception:
        tables = []
    for table in tables:
        raw_text = ' '.join(
            ' '.join(cell or '' for cell in row)
            for row in table.extract()
        )
        raw_tables.append({
            'bbox': [float(v) for v in table.bbox],
            'text': raw_text,
        })

    raw_blocks = []
    for raw in page.get_text('dict').get('blocks', []):
        bbox = [float(v) for v in raw['bbox']]
        block_type = raw.get('type', 0)
        if block_type == 1:
            raw_blocks.append({'type': 1, 'bbox': bbox})
            continue
        lines = []
        for line in raw.get('lines', []):
            spans = [
                {
                    'text': span.get('text', ''),
                    'font': span.get('font', ''),
                    'size': float(span.get('size') or 0.0),
                }
                for span in line.get('spans', [])
            ]
            lines.append({
                'bbox': [float(v) for v in line['bbox']],
                'spans': spans,
            })
        raw_blocks.append({'type': block_type, 'bbox': bbox, 'lines': lines})

    return {
        'width': float(page.rect.width),
        'height': float(page.rect.height),
        'raw_blocks': raw_blocks,
        'raw_tables': raw_tables,
    }


def run_gate(source, rendered, *, mode='reproduction', declared_fonts=None,
             tolerances=None, translation=None) -> dict:
    """Compare ``source`` with ``rendered`` and return the fidelity report."""
    if mode not in MODES:
        raise ValueError(f"unknown fidelity mode {mode!r}; expected one of {MODES}")
    source_sha = _sha256(source)
    rendered_sha = _sha256(rendered)
    source_doc = _open_pdf(source)
    rendered_doc = _open_pdf(rendered)
    try:
        source_pages = [_extract_page_payload(page) for page in source_doc]
        rendered_pages = [_extract_page_payload(page) for page in rendered_doc]
    finally:
        source_doc.close()
        rendered_doc.close()

    return _rust_call(
        'evaluate_pdf_fidelity_gate',
        {
            'mode': mode,
            'source_pages': source_pages,
            'rendered_pages': rendered_pages,
            'source_sha256': source_sha,
            'rendered_sha256': rendered_sha,
            'declared_fonts': sanitize_json(declared_fonts),
            'tolerances': sanitize_json(tolerances),
            'translation': sanitize_json(translation),
        },
    )


def write_report(report: dict, path) -> None:
    Path(path).write_text(json.dumps(report, ensure_ascii=False, indent=2),
                          encoding='utf-8')


def main(argv=None) -> int:
    """CLI entry point: 0 pass, 1 fidelity failure, 2 unusable invocation."""
    parser = argparse.ArgumentParser(
        prog='python -m lib.paper.builds.pdf_fidelity',
        description='Compare a born-digital PDF with our rendered reproduction.')
    parser.add_argument('--source', required=True, help='original born-digital PDF')
    parser.add_argument('--rendered', required=True, help='our rendered PDF')
    parser.add_argument('--fonts', help='JSON declared stack, e.g. '
                                        '\'{"latin":["Helvetica"],"cjk":["Heiti"]}\'')
    parser.add_argument('--mode', choices=MODES, default='reproduction',
                        help='reproduction (default) or translation')
    parser.add_argument('--translation',
                        help='JSON translation manifest (translation mode only)')
    parser.add_argument('--report', help='write the JSON report to this path')
    parser.add_argument('--quiet', action='store_true', help='do not print the report')
    args = parser.parse_args(argv)
    try:
        declared = json.loads(args.fonts) if args.fonts else None
        translation = (json.loads(Path(args.translation).read_text(encoding='utf-8'))
                       if args.translation else None)
        report = run_gate(args.source, args.rendered, mode=args.mode,
                          declared_fonts=declared, translation=translation)
    except Exception as exc:  # unusable input, never a fidelity verdict
        print(f'pdf fidelity gate error: {type(exc).__name__}: {exc}', file=sys.stderr)
        return 2
    if args.report:
        write_report(report, args.report)
    if not args.quiet:
        print(json.dumps(report, ensure_ascii=False, indent=2))
    return 0 if report['ok'] else 1


if __name__ == '__main__':  # pragma: no cover
    raise SystemExit(main())
