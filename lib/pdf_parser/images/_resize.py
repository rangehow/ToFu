"""Image resize/crop utilities; load Pillow only inside actual resize work."""

import base64
import io

from lib.billing import _rust_bridge
from lib.log import get_logger

logger = get_logger(__name__)


def _auto_crop_whitespace(img, threshold=245, min_margin=4):
    """Trim near-white borders from an image."""
    import numpy as np
    arr = np.asarray(img)
    coords = np.argwhere(arr.min(axis=2) < threshold)
    if len(coords) < 20:
        return img
    y0, x0 = coords.min(axis=0)
    y1, x1 = coords.max(axis=0)
    w, h = img.size
    x0, y0 = max(0, x0 - min_margin), max(0, y0 - min_margin)
    x1, y1 = min(w - 1, x1 + min_margin), min(h - 1, y1 + min_margin)
    if 1.0 - ((x1 - x0) * (y1 - y0)) / (w * h) < 0.03:
        return img
    return img.crop((x0, y0, x1 + 1, y1 + 1))


def resize_image_bytes(img_bytes: bytes, max_width: int = 1800,
                       fmt: str = 'JPEG', quality: int = 90
                       ) -> tuple[str, str, int | None, int | None]:
    """Resize image bytes, return (base64, mediaType, width, height)."""
    source_buf: io.BytesIO | None = None
    out_buf: io.BytesIO | None = None
    try:
        from PIL import Image as PILImage

        source_buf = io.BytesIO(img_bytes)
        img = PILImage.open(source_buf)
        if img.mode in ('RGBA', 'P', 'LA'):
            img = img.convert('RGBA')
            bg = PILImage.new('RGB', img.size, (255, 255, 255))
            bg.paste(img, mask=img.split()[3])
            img = bg
        elif img.mode != 'RGB':
            img = img.convert('RGB')
        img = _auto_crop_whitespace(img)
        w, h = img.size
        if w > max_width:
            img = img.resize((max_width, int(h * (max_width / w))), PILImage.LANCZOS)
        out_buf = io.BytesIO()
        img.save(out_buf, format=fmt, quality=quality, optimize=True)
        return base64.b64encode(out_buf.getvalue()).decode(), f'image/{fmt.lower()}', img.width, img.height
    except Exception as e:
        logger.warning('[PDF] image resize/compress failed, using raw bytes: %s', e, exc_info=True)
        mt = _rust_bridge.call('pdf_resize_sniff_media_type', {'head': list(img_bytes[:4])})
        return base64.b64encode(img_bytes).decode(), mt, None, None
    finally:
        if out_buf is not None:
            out_buf.close()
        if source_buf is not None:
            source_buf.close()
