"""lib/doc_parser/_legacy.py — Legacy binary Office (97-2003) text extractors (Rust-backed)."""

import base64
import io

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

from lib.doc_parser._plain import _binary_text_extract, _wire_limit

logger = get_logger(__name__)


def _leg(kind: str, method: str, text: str = '', detail: str = '', warnings: list[str] | None = None) -> dict:
    return _tail_call('doc_parser.legacy_result', {
        'kind': kind, 'method': method, 'text': text,
        'detail': detail, 'warnings': warnings or [],
    })


def _extract_doc_legacy(file_bytes: bytes, limit: int) -> dict:
    """Extract text from legacy .doc (Word 97-2003) files."""
    try:
        import olefile
        ole = olefile.OleFileIO(io.BytesIO(file_bytes))
        streams_b64: list[str] = []
        try:
            for name in ('WordDocument', '1Table', '0Table'):
                if ole.exists(name):
                    try:
                        streams_b64.append(base64.b64encode(ole.openstream(name).read()).decode('ascii'))
                    except Exception as exc:
                        logger.debug('[DocParser] OLE stream read failed: %s', exc)
        finally:
            ole.close()
        if streams_b64:
            res = _tail_call('doc_parser.extract_doc_legacy_streams', {
                'streams_b64': streams_b64, 'limit': _wire_limit(limit),
            })
            if res['found']:
                return res['result']
    except ImportError:
        logger.debug('[DocParser] olefile not installed, trying binary fallback for .doc')
    except Exception as exc:
        logger.warning('[DocParser] olefile extraction failed for .doc: %s', exc)

    text = _binary_text_extract(file_bytes, limit)
    return _leg('doc', 'binary-scan (.doc)', text) if text else _leg('doc', 'unsupported')


def _extract_xls_legacy(file_bytes: bytes, limit: int) -> dict:
    """Extract text from legacy .xls (Excel 97-2003) files using xlrd."""
    try:
        import xlrd
    except ImportError:
        logger.warning('[DocParser] xlrd not installed, cannot parse .xls')
        return _leg('xls', 'unavailable')
    try:
        wb = xlrd.open_workbook(file_contents=file_bytes)
    except Exception as exc:
        logger.error('[DocParser] Failed to open .xls: %s', exc, exc_info=True)
        return _leg('xls', 'error', detail=str(exc))

    sheets = []
    for si in range(wb.nsheets):
        ws = wb.sheet_by_index(si)
        rows = []
        for ri in range(ws.nrows):
            cells = []
            for ci in range(ws.ncols):
                cell = ws.cell(ri, ci)
                if cell.ctype == xlrd.XL_CELL_DATE:
                    try:
                        dt = xlrd.xldate_as_datetime(cell.value, wb.datemode)
                        cells.append(dt.strftime('%Y-%m-%d %H:%M:%S').removesuffix(' 00:00:00'))
                    except (ValueError, TypeError, OverflowError):
                        cells.append(str(cell.value))
                elif cell.ctype == xlrd.XL_CELL_NUMBER:
                    v = cell.value
                    cells.append(str(int(v)) if v == int(v) else str(v))
                elif cell.ctype == xlrd.XL_CELL_BOOLEAN:
                    cells.append('TRUE' if cell.value else 'FALSE')
                else:
                    cells.append(str(cell.value) if cell.value else '')
            rows.append(cells)
        sheets.append({'name': ws.name, 'rows': rows})
    return _tail_call('doc_parser.assemble_xls_legacy', {'sheets': sheets, 'limit': _wire_limit(limit)})


def _extract_ppt_legacy(file_bytes: bytes, limit: int) -> dict:
    """Extract text from legacy .ppt (PowerPoint 97-2003) files."""
    try:
        import olefile
    except ImportError:
        logger.warning('[DocParser] olefile not installed, cannot parse .ppt')
        return _leg('ppt', 'unavailable')
    try:
        ole = olefile.OleFileIO(io.BytesIO(file_bytes))
        try:
            if not ole.exists('PowerPoint Document'):
                text = _binary_text_extract(file_bytes, limit)
                if text:
                    return _leg('ppt', 'binary-scan (.ppt)', text, warnings=['Extracted via binary text scan'])
                return _leg('ppt', 'error')
            raw = ole.openstream('PowerPoint Document').read()
        finally:
            ole.close()
        res = _tail_call('doc_parser.parse_ppt_legacy_stream', {
            'raw_b64': base64.b64encode(raw).decode('ascii'), 'limit': _wire_limit(limit),
        })
        if res['found']:
            return res['result']
    except Exception as exc:
        logger.warning('[DocParser] olefile extraction failed for .ppt: %s', exc)

    text = _binary_text_extract(file_bytes, limit)
    return _leg('ppt', 'binary-scan (.ppt)', text) if text else _leg('ppt', 'unsupported')
