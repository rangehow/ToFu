"""PDF figure/table detection and clipping; Pillow loads only for stitching (Rust-backed)."""

import io
import re

from lib.billing import _rust_bridge
from lib.log import get_logger
from lib.pdf_parser._common import pymupdf
from lib.pdf_parser.images._resize import resize_image_bytes

logger = get_logger(__name__)
_FIGURE_CAP_RE = re.compile(r'^\s*(?:Figure|Fig\.?|图)\s*\.?\s*\d', re.IGNORECASE)
_TABLE_CAP_RE = re.compile(r'^\s*(?:Table|Tab\.?|表)\s*\.?\s*\d', re.IGNORECASE)
_SECTION_HEAD_RE = re.compile(r'^\s*\d+(?:\.\d+){0,3}\s+[A-Z\u4e00-\u9fff]')


def _rect4(r) -> list[float]:
    rr = pymupdf.Rect(r)
    return [float(rr.x0), float(rr.y0), float(rr.x1), float(rr.y1)]


def _merge_nearby_rects(rects, gap=25):
    if not rects:
        return []
    return [pymupdf.Rect(*b) for b in _rust_bridge.call('pdf_images_merge_rects', {'rects': [_rect4(r) for r in rects], 'gap': float(gap)})]


def _extract_raw_page_blocks(page) -> list[dict]:
    try:
        blocks = page.get_text('dict').get('blocks', [])
    except Exception:
        return []
    raw = []
    for b in blocks:
        bbox = pymupdf.Rect(b['bbox'])
        if bbox.is_empty or bbox.is_infinite:
            continue
        btype = b.get('type')
        text = ''.join(s.get('text', '') for ln in b.get('lines', []) for s in ln.get('spans', [])) if btype == 0 else ''
        raw.append({'type': btype, 'bbox': [float(bbox.x0), float(bbox.y0), float(bbox.x1), float(bbox.y1)], 'text': text})
    return raw


def _parse_page_blocks(page):
    raw = _extract_raw_page_blocks(page)
    if not raw:
        return []
    return [(pymupdf.Rect(*b), t, k) for b, t, k in _rust_bridge.call('pdf_images_parse_page_blocks', {'blocks': raw})['entries']]


def _is_body_text(rect, text, page_width):
    return bool(_rust_bridge.call('pdf_images_is_body_text', {'rect': _rect4(rect), 'text': text, 'page_width': float(page_width)}))


def detect_and_clip_figures(page, page_idx, total_pages, max_image_width=1800, min_dim=80, min_bytes=2000, *, doc=None):
    raw = _extract_raw_page_blocks(page)
    if not raw:
        return []
    parsed = _rust_bridge.call('pdf_images_parse_page_blocks', {'blocks': raw})
    if not parsed['has_any_cap']:
        return []
    table_bboxes = []
    if parsed['has_table_cap']:
        try:
            table_bboxes = [_rect4(tab.bbox) for tab in page.find_tables().tables]
        except Exception as e:
            logger.warning('[PDF] table detection failed on page %d: %s', page_idx, e, exc_info=True)
    plans = _rust_bridge.call('pdf_images_plan_clips', {
        'pw': float(page.rect.width), 'ph': float(page.rect.height), 'page_idx': page_idx, 'total_pages': total_pages,
        'max_image_width': float(max_image_width), 'min_dim': float(min_dim), 'entries': parsed['entries'], 'table_bboxes': table_bboxes,
    })
    results = []
    for plan in plans:
        clip, zoom, source = pymupdf.Rect(*plan['clip']), float(plan['zoom']), plan['source']
        try:
            pix = page.get_pixmap(matrix=pymupdf.Matrix(zoom, zoom), clip=clip, alpha=False)
        except Exception:
            continue
        if pix.width < min_dim or pix.height < 40:
            continue
        raw_png = pix.tobytes('png')
        if len(raw_png) < min_bytes:
            continue
        composite_pages, pix_w, pix_h = [page_idx + 1], pix.width, pix.height
        if plan['check_continuation'] and doc is not None:
            try:
                if (stitched := _try_stitch_next_page_table(doc[page_idx + 1], clip, pix, max_image_width=max_image_width)) is not None:
                    raw_png, pix_w, pix_h = stitched
                    composite_pages.append(page_idx + 2)
                    source = 'table_clip_multi'
            except Exception:
                pass
        b64, mt, w, h = resize_image_bytes(raw_png, max_image_width)
        results.append({
            'base64': b64, 'mediaType': mt, 'page': page_idx + 1, 'width': w or pix_w, 'height': h or pix_h,
            'sizeKB': len(b64) * 3 // 4 // 1024, 'source': source, 'caption': plan['caption'],
            'pages': composite_pages, 'bbox': plan['rounded_bbox'],
        })
    return results


def _try_stitch_next_page_table(next_page, base_clip, base_pix, *, max_image_width=1800, min_continuation_height=40):
    raw = _extract_raw_page_blocks(next_page)
    if not raw:
        return None
    parsed = _rust_bridge.call('pdf_images_parse_page_blocks', {'blocks': raw})
    if not _rust_bridge.call('pdf_images_check_continuation_top', {'entries': parsed['entries']}):
        return None
    try:
        table_bboxes = [_rect4(tab.bbox) for tab in next_page.find_tables().tables]
    except Exception:
        table_bboxes = []
    plan = _rust_bridge.call('pdf_images_plan_continuation', {
        'npw': float(next_page.rect.width), 'nph': float(next_page.rect.height), 'base_clip': _rect4(base_clip),
        'base_w': float(base_pix.width), 'min_continuation_height': float(min_continuation_height),
        'entries': parsed['entries'], 'table_bboxes': table_bboxes,
    })
    if plan is None:
        return None
    try:
        cont_pix = next_page.get_pixmap(matrix=pymupdf.Matrix(float(plan['zoom']), float(plan['zoom'])), clip=pymupdf.Rect(*plan['clip']), alpha=False)
        from PIL import Image as PILImage
        base_img, cont_img = PILImage.open(io.BytesIO(base_pix.tobytes('png'))), PILImage.open(io.BytesIO(cont_pix.tobytes('png')))
        if cont_img.width != base_img.width:
            cont_img = cont_img.resize((base_img.width, int(cont_img.height * (base_img.width / cont_img.width))), PILImage.LANCZOS)
        composite = PILImage.new('RGB', (base_img.width, base_img.height + 6 + cont_img.height), (255, 255, 255))
        composite.paste(base_img.convert('RGB'), (0, 0))
        composite.paste(cont_img.convert('RGB'), (0, base_img.height + 6))
        out = io.BytesIO()
        composite.save(out, format='PNG', optimize=True)
        return out.getvalue(), composite.width, composite.height
    except Exception:
        return None
