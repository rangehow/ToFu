"""lib/doc_parser/_office.py — Modern OOXML (Office 2007+) text extractors (Rust-backed)."""

import io
import posixpath
import xml.etree.ElementTree as ET
import zipfile

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

from lib.doc_parser._plain import _wire_limit
from lib.doc_parser._tables import _prep_cell

logger = get_logger(__name__)


def _err(text: str, method: str, warning: str, total_pages: int = 0) -> dict:
    return {
        'text': text, 'textLength': 0, 'totalPages': total_pages,
        'isScanned': False, 'method': method, 'warnings': [warning],
    }


def _resolve_target(base: str, target: str) -> str:
    return str(_tail_call('doc_parser.resolve_ooxml_target', {'base': base, 'target': target}))


def _xlsx_defined_tables(file_bytes: bytes) -> dict[str, list[tuple[str, str]]]:
    """Read Excel display names/ranges without loading a writable workbook."""
    rel_ns = 'http://schemas.openxmlformats.org/officeDocument/2006/relationships'
    pkg_rel_ns = 'http://schemas.openxmlformats.org/package/2006/relationships'
    main_ns = 'http://schemas.openxmlformats.org/spreadsheetml/2006/main'
    out: dict[str, list[tuple[str, str]]] = {}
    try:
        with zipfile.ZipFile(io.BytesIO(file_bytes)) as archive:
            workbook = ET.fromstring(archive.read('xl/workbook.xml'))
            wb_rels = ET.fromstring(archive.read('xl/_rels/workbook.xml.rels'))
            targets = {r.attrib.get('Id', ''): r.attrib.get('Target', '')
                       for r in wb_rels.findall(f'{{{pkg_rel_ns}}}Relationship')}
            for sheet in workbook.findall(f'.//{{{main_ns}}}sheet'):
                sheet_name = sheet.attrib.get('name', '')
                target = targets.get(sheet.attrib.get(f'{{{rel_ns}}}id', ''), '')
                if not target:
                    continue
                sheet_path = _resolve_target('xl', target)
                rel_path = posixpath.join(posixpath.dirname(sheet_path), '_rels',
                                          posixpath.basename(sheet_path) + '.rels')
                try:
                    sheet_xml = ET.fromstring(archive.read(sheet_path))
                    sheet_rels = ET.fromstring(archive.read(rel_path))
                except KeyError:
                    continue
                t_targets = {r.attrib.get('Id', ''): r.attrib.get('Target', '')
                             for r in sheet_rels.findall(f'{{{pkg_rel_ns}}}Relationship')
                             if r.attrib.get('Type', '').endswith('/table')}
                for part in sheet_xml.findall(f'.//{{{main_ns}}}tablePart'):
                    tt = t_targets.get(part.attrib.get(f'{{{rel_ns}}}id', ''), '')
                    if not tt:
                        continue
                    try:
                        tbl = ET.fromstring(archive.read(_resolve_target(posixpath.dirname(sheet_path), tt)))
                    except KeyError:
                        continue
                    name = tbl.attrib.get('displayName') or tbl.attrib.get('name') or ''
                    if name:
                        out.setdefault(sheet_name, []).append((name, tbl.attrib.get('ref') or ''))
    except Exception as exc:
        logger.debug('[DocParser] Excel table metadata unavailable: %s', exc)
    return out


def _apply_text_limit(text: str, limit: int, warnings: list[str], *, detail: str = '') -> str:
    res = _tail_call('doc_parser.apply_text_limit', {
        'text': text, 'limit': _wire_limit(limit), 'detail': detail,
    })
    if res['warning']:
        warnings.append(res['warning'])
    return str(res['text'])


def _extract_docx(file_bytes: bytes, limit: int) -> dict:
    try:
        import docx
    except ImportError:
        return _err('[python-docx not installed — run: pip install python-docx]',
                    'unavailable', 'python-docx not installed', total_pages=1)
    try:
        doc = docx.Document(io.BytesIO(file_bytes))
    except Exception as exc:
        logger.error('[DocParser] Failed to open .docx: %s', exc, exc_info=True)
        return _err(f'[Failed to parse .docx: {exc}]', 'error', str(exc), total_pages=1)

    return _tail_call('doc_parser.assemble_docx', {
        'paragraphs': [{'style': (p.style.name or '') if p.style else '', 'text': p.text} for p in doc.paragraphs],
        'tables': [[[c.text for c in r.cells] for r in t.rows] for t in doc.tables],
        'limit': _wire_limit(limit),
    })


def _extract_pptx(file_bytes: bytes, limit: int) -> dict:
    try:
        from pptx import Presentation
        from pptx.enum.shapes import MSO_SHAPE_TYPE
    except ImportError:
        return _err('[python-pptx not installed — run: pip install python-pptx]',
                    'unavailable', 'python-pptx not installed')
    try:
        prs = Presentation(io.BytesIO(file_bytes))
    except Exception as exc:
        logger.error('[DocParser] Failed to open .pptx: %s', exc, exc_info=True)
        return _err(f'[Failed to parse .pptx: {exc}]', 'error', str(exc))

    slides: list[list[dict]] = []
    for slide in prs.slides:
        items: list[dict] = []
        iters = [iter(slide.shapes)]
        while iters:
            try:
                shape = next(iters[-1])
            except StopIteration:
                iters.pop()
                continue
            if shape.shape_type == MSO_SHAPE_TYPE.GROUP:
                iters.append(iter(shape.shapes))
            elif getattr(shape, 'has_table', False):
                items.append({'kind': 'table', 'rows': [[c.text for c in r.cells] for r in shape.table.rows]})
            elif shape.has_text_frame:
                items.extend({'kind': 'text', 'text': p.text} for p in shape.text_frame.paragraphs)
        slides.append(items)
    return _tail_call('doc_parser.assemble_pptx', {'slides': slides, 'limit': _wire_limit(limit)})


def _extract_xlsx(file_bytes: bytes, limit: int, *, robust: bool = False) -> dict:
    try:
        import openpyxl
    except ImportError:
        return _err('[openpyxl not installed — run: pip install openpyxl]',
                    'unavailable', 'openpyxl not installed')
    try:
        wb = openpyxl.load_workbook(io.BytesIO(file_bytes), read_only=True, data_only=True)
    except Exception as exc:
        logger.error('[DocParser] Failed to open .xlsx: %s', exc, exc_info=True)
        return _err(f'[Failed to parse .xlsx: {exc}]', 'error', str(exc))

    try:
        defined = _xlsx_defined_tables(file_bytes) if robust else {}
        sheets = []
        for name in wb.sheetnames:
            ws = wb[name]
            ws.reset_dimensions()
            sheets.append({'name': name, 'rows': [[_prep_cell(c) for c in r] for r in ws.iter_rows(values_only=True)]})
    finally:
        wb.close()
    return _tail_call('doc_parser.assemble_xlsx', {
        'sheets': sheets,
        'defined_tables': {k: [list(p) for p in v] for k, v in defined.items()},
        'limit': _wire_limit(limit), 'robust': bool(robust),
    })
