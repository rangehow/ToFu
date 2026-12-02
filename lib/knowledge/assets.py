"""Local extraction and normalization of visual knowledge evidence."""

from __future__ import annotations

import base64
import hashlib
import io
import os
import zipfile

from lib.log import get_logger
from lib.pdf_parser.admission import CLASSIC_PDF_ADMISSION

from . import _rust_bridge
from .asset_spool import AssetSpoolError, OwnedAssetSequence
from .resource_policy import KnowledgeVisualBudget, resolve_knowledge_visual_budget

logger = get_logger(__name__)

IMAGE_EXTENSIONS = ('.png', '.jpg', '.jpeg', '.gif', '.webp', '.bmp')


class KnowledgeImageError(ValueError):
    """A safe, user-facing image validation failure."""


def _head_b64(raw: bytes) -> str:
    return base64.b64encode(bytes(raw[:16])).decode('ascii')


def detect_image_mime(raw: bytes) -> str:
    """Return a supported raster MIME from magic bytes, or ``''``."""
    return _rust_bridge.call(
        'knowledge_detect_image_mime', {'head_b64': _head_b64(raw)})


def inspect_image(
    raw: bytes,
    *,
    expected_mime: str = '',
    _budget: KnowledgeVisualBudget | None = None,
) -> dict:
    """Validate image structure and return canonical immutable metadata."""
    budget = _budget or resolve_knowledge_visual_budget()
    header = _rust_bridge.call('knowledge_validate_image_header', {
        'head_b64': _head_b64(raw),
        'size_bytes': len(raw),
        'expected_mime': expected_mime,
        'max_asset_bytes': budget.max_asset_bytes,
    })
    try:
        from PIL import Image
    except ImportError as exc:
        raise KnowledgeImageError('Local image support is unavailable') from exc
    try:
        with Image.open(io.BytesIO(raw)) as image:
            width, height = image.size
            image.verify()
    except (OSError, ValueError) as exc:
        raise KnowledgeImageError(f'Invalid image data: {exc}') from exc
    return _rust_bridge.call('knowledge_validate_image_dimensions', {
        'width': int(width),
        'height': int(height),
        'max_image_pixels': budget.max_image_pixels,
        'mime_type': header['mime_type'],
        'suffix': header['suffix'],
        'size_bytes': len(raw),
        'sha256': hashlib.sha256(raw).hexdigest(),
    })


def _ocr_image(raw: bytes, mime_type: str) -> str:
    """Best-effort local OCR. Missing Tesseract is a normal empty result."""
    from .ocr import recognize_image
    try:
        return recognize_image(raw, mime_type)
    except Exception as exc:
        logger.debug('[Knowledge] image OCR unavailable: %s', exc)
        return ''


def standalone_image(raw: bytes, filename: str, *, ocr: bool = True) -> dict:
    """Validate one image; ``ocr=False`` leaves its OCR text to a later job."""
    metadata = inspect_image(raw, _budget=resolve_knowledge_visual_budget())
    return {
        **_rust_bridge.call('knowledge_normalize_asset_record', {
            'metadata': metadata,
            'values': {
                'kind': 'image', 'caption': os.path.basename(filename or 'image'),
                'ocr_text': _ocr_image(raw, metadata['mime_type']) if ocr else '',
                'source': 'standalone',
            },
        }),
        'raw': raw,
    }


def _asset_from_raw(
    raw: bytes, *, _budget: KnowledgeVisualBudget | None = None,
    _metadata: dict | None = None, **values,
) -> dict:
    metadata = _metadata or inspect_image(raw, _budget=_budget)
    return {
        **_rust_bridge.call('knowledge_normalize_asset_record', {
            'metadata': metadata, 'values': values,
        }, sanitize=True, nonjson_as_null=True),
        'raw': raw,
    }


def extract_pdf_assets(raw: bytes) -> tuple[OwnedAssetSequence, list[str]]:
    """Admit and extract captioned figures/tables and image-only pages."""
    lease = CLASSIC_PDF_ADMISSION.reserve()
    try:
        return _extract_pdf_assets_without_admission(raw)
    finally:
        lease.release()


def _extract_pdf_assets_without_admission(
    raw: bytes,
    *,
    _budget: KnowledgeVisualBudget | None = None,
) -> tuple[OwnedAssetSequence, list[str]]:
    """Extract visuals after the caller has reserved classic PDF capacity."""
    budget = _budget or resolve_knowledge_visual_budget()
    warnings: list[str] = []
    assets = OwnedAssetSequence()
    seen_embedded_xrefs: set[int] = set()
    try:
        try:
            import pymupdf
        except ImportError:
            import fitz as pymupdf
        from lib.pdf_parser._common import PYMUPDF_LOCK
        from lib.pdf_parser.images import detect_and_clip_figures
        with PYMUPDF_LOCK:
            doc = pymupdf.open(stream=raw, filetype='pdf')
            try:
                total_pages = doc.page_count
                for page_index in range(total_pages):
                    page = doc[page_index]
                    page_text = (page.get_text('text') or '').strip()
                    try:
                        figures = detect_and_clip_figures(
                            page, page_index, total_pages, doc=doc)
                    except Exception as exc:
                        logger.warning(
                            '[Knowledge] visual detection failed on page %d: %s',
                            page_index + 1, exc)
                        figures = []
                    for figure in figures:
                        try:
                            image_raw = base64.b64decode(
                                str(figure.get('base64') or ''), validate=True)
                            source = str(figure.get('source') or 'figure_clip')
                            assets.append(_asset_from_raw(
                                image_raw, _budget=budget,
                                kind='table' if source.startswith('table') else 'figure',
                                page=figure.get('page') or page_index + 1,
                                pages=figure.get('pages') or [page_index + 1],
                                bbox=figure.get('bbox') or [],
                                caption=figure.get('caption') or '',
                                ocr_text=page_text[:20_000], source=source))
                        except AssetSpoolError:
                            raise
                        except (KnowledgeImageError, ValueError) as exc:
                            logger.debug('[Knowledge] skipped invalid PDF visual: %s', exc)
                    try:
                        embedded = page.get_images(full=True)
                    except Exception as exc:
                        logger.debug(
                            '[Knowledge] embedded PDF image listing failed: %s', exc)
                        embedded = []
                    captioned_boxes = [
                        [float(c) for c in figure['bbox']]
                        for figure in figures
                        if isinstance(figure.get('bbox'), list) and len(figure['bbox']) == 4
                    ]
                    for image_info in embedded:
                        try:
                            xref = int(image_info[0])
                            if xref <= 0 or xref in seen_embedded_xrefs:
                                continue
                            seen_embedded_xrefs.add(xref)
                            try:
                                image_rects = [
                                    [float(r.x0), float(r.y0), float(r.x1), float(r.y1)]
                                    for r in page.get_image_rects(xref)
                                ]
                            except Exception as exc:
                                logger.debug(
                                    '[Knowledge] PDF image bounds unavailable for xref %s: %s',
                                    xref, exc)
                                image_rects = []
                            if captioned_boxes and image_rects and _rust_bridge.call(
                                'knowledge_pdf_check_embedded_rects', {
                                    'image_rects': image_rects,
                                    'captioned_boxes': captioned_boxes,
                                },
                            ):
                                continue
                            image_raw = (doc.extract_image(xref) or {}).get('image') or b''
                            try:
                                metadata = inspect_image(image_raw, _budget=budget)
                            except KnowledgeImageError:
                                pix = pymupdf.Pixmap(doc, xref)
                                try:
                                    if pix.alpha or pix.colorspace is None:
                                        converted = pymupdf.Pixmap(pymupdf.csRGB, pix)
                                        try:
                                            image_raw = converted.tobytes('png')
                                        finally:
                                            converted = None
                                    else:
                                        image_raw = pix.tobytes('png')
                                finally:
                                    pix = None
                                metadata = inspect_image(image_raw, _budget=budget)
                            if (metadata['width'] < 100 or metadata['height'] < 60
                                    or metadata['size_bytes'] < 2_000):
                                continue
                            assets.append(_asset_from_raw(
                                image_raw, _budget=budget, _metadata=metadata,
                                kind='image', page=page_index + 1, pages=[page_index + 1],
                                caption=f'Embedded image on page {page_index + 1}',
                                ocr_text=page_text[:20_000], source='embedded_pdf'))
                        except AssetSpoolError:
                            raise
                        except Exception as exc:
                            logger.debug('[Knowledge] skipped embedded PDF image: %s', exc)
                    if len(page_text) < 80:
                        try:
                            pix = page.get_pixmap(dpi=130, alpha=False)
                            assets.append(_asset_from_raw(
                                pix.tobytes('jpeg'), _budget=budget,
                                kind='page', page=page_index + 1, pages=[page_index + 1],
                                caption=f'Page {page_index + 1}',
                                ocr_text=page_text, source='scanned_page'))
                        except AssetSpoolError:
                            raise
                        except Exception as exc:
                            logger.debug('[Knowledge] scanned page render failed: %s', exc)
            finally:
                doc.close()
    except AssetSpoolError:
        assets.close()
        raise
    except Exception as exc:
        logger.warning('[Knowledge] PDF visual extraction unavailable: %s', exc)
        warnings.append('PDF images could not be extracted; text indexing still succeeded')
    return assets, warnings


def extract_package_assets(raw: bytes) -> tuple[OwnedAssetSequence, list[str]]:
    """Extract raster media embedded in OOXML/OpenDocument packages."""
    budget = resolve_knowledge_visual_budget()
    assets = OwnedAssetSequence()
    warnings: list[str] = []
    seen: set[str] = set()
    try:
        with zipfile.ZipFile(io.BytesIO(raw)) as archive:
            infos = archive.infolist()
            matched = _rust_bridge.call(
                'knowledge_filter_ooxml_media_names',
                {'names': [info.filename for info in infos]})
            for item in matched:
                info = infos[item['index']]
                name = item['name']
                try:
                    image_raw = archive.read(info)
                    digest = hashlib.sha256(image_raw).hexdigest()
                    if digest in seen:
                        continue
                    assets.append(_asset_from_raw(
                        image_raw, _budget=budget, kind='image',
                        caption=item['caption'], source=name))
                    seen.add(digest)
                except (KnowledgeImageError, OSError, RuntimeError) as exc:
                    if isinstance(exc, AssetSpoolError):
                        assets.close()
                        raise
                    logger.debug(
                        '[Knowledge] skipped embedded image %s: %s', name, exc)
    except (zipfile.BadZipFile, OSError) as exc:
        if isinstance(exc, AssetSpoolError):
            assets.close()
            raise
        logger.debug('[Knowledge] embedded-image extraction failed: %s', exc)
    return assets, warnings


def proxy_text(document_name: str, asset: dict) -> str:
    """Build the canonical searchable textual surrogate for one image."""
    return _rust_bridge.call('knowledge_proxy_text', {
        'document_name': str(document_name or ''),
        'asset': {
            'page': int(asset.get('page') or 0),
            'kind': str(asset.get('kind') or 'image'),
            'caption': str(asset.get('caption') or ''),
            'ocr_text': str(asset.get('ocr_text') or ''),
            'description': str(asset.get('description') or ''),
        },
    })


def model_ready_image(raw: bytes, mime_type: str) -> tuple[bytes, str]:
    """Normalize an asset to provider-safe JPEG while bounding prompt size."""
    if mime_type in ('image/jpeg', 'image/png', 'image/gif', 'image/webp') \
            and len(raw) <= 1024 * 1024:
        return raw, mime_type
    try:
        from PIL import Image
        with Image.open(io.BytesIO(raw)) as source:
            source.seek(0)
            image = source.copy()
            image.thumbnail((1800, 1800))
            if image.mode in ('RGBA', 'LA'):
                background = Image.new('RGB', image.size, 'white')
                background.paste(image.convert('RGB'), mask=image.getchannel('A'))
                image = background
            elif image.mode != 'RGB':
                image = image.convert('RGB')
            limit, quality, encoded = 1536 * 1024, 88, b''
            for _attempt in range(5):
                output = io.BytesIO()
                image.save(output, format='JPEG', quality=quality, optimize=True)
                encoded = output.getvalue()
                if len(encoded) <= limit or max(image.size) <= 640:
                    break
                ratio = max(0.58, min(0.88, (limit / len(encoded)) ** 0.5))
                image = image.resize(
                    (max(1, int(image.width * ratio)),
                     max(1, int(image.height * ratio))), Image.LANCZOS)
                quality = max(68, quality - 5)
            return encoded, 'image/jpeg'
    except Exception as exc:
        raise KnowledgeImageError(f'Image could not be prepared for the model: {exc}') from exc


__all__ = [
    'IMAGE_EXTENSIONS', 'KnowledgeImageError', 'detect_image_mime',
    'extract_package_assets', 'extract_pdf_assets', 'inspect_image',
    'model_ready_image', 'proxy_text', 'standalone_image',
]
