"""lib/file_reader/_image.py — Image reading, inspection, and compression (Rust-backed)."""

import base64
import io
import os

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)

_IMAGE_MAGICS = {
    b'\x89PNG': 'image/png', b'\xff\xd8': 'image/jpeg',
    b'GIF8': 'image/gif', b'RIFF': 'image/webp', b'BM': 'image/bmp',
}
_INSPECT_MAX_PX = 4000
_INSPECT_JPEG_QUALITY = 88


def _read_image(path: str, ext: str, file_size: int) -> dict | str:
    try:
        with open(path, 'rb') as f:
            raw = f.read()
    except Exception as exc:
        logger.error('[FileReader] Failed to read image %s: %s', path, exc, exc_info=True)
        return f'Error: Failed to read image: {exc}'

    original_size = len(raw)
    plan = _tail_call('file_reader.plan_read_image', {
        'head_b64': base64.b64encode(raw[:16]).decode('ascii'), 'ext': ext, 'original_size': original_size,
    })
    mime, compressed = plan['mime'], False
    if plan['should_compress']:
        try:
            raw, mime, compressed = _compress_image(raw, max_kb=1024)
        except Exception as exc:
            logger.warning('[FileReader] Image compression failed, using original: %s', exc)
    out = _tail_call('file_reader.build_image_result', {
        'filename': os.path.basename(path), 'mime': mime,
        'original_size': original_size, 'compressed_size': len(raw), 'compressed': compressed,
    })
    out['dataUrl'] = f"data:{mime};base64,{base64.b64encode(raw).decode('ascii')}"
    return out


def inspect_image_file(path, *, crop=None, rotate=0, zoom=None, grid=False):
    norm = _tail_call('file_reader.normalize_path', {'path': path})
    resolved = os.path.abspath(os.path.expanduser(norm['path']))
    if not os.path.isfile(resolved):
        return f'Error: File not found: {resolved}'
    chk = _tail_call('file_reader.validate_inspect_ext', {'ext': os.path.splitext(resolved)[1].lower()})
    if not chk['ok']:
        return chk['error']
    try:
        with open(resolved, 'rb') as f:
            raw = f.read()
    except Exception as exc:
        logger.error('[FileReader] inspect_image failed to read %s: %s', resolved, exc, exc_info=True)
        return f'Error: Failed to open image: {exc}'
    return inspect_image_bytes(raw, source_name=os.path.basename(resolved),
                               crop=crop, rotate=rotate, zoom=zoom, grid=grid)


def inspect_image_bytes(raw, *, source_name='image', crop=None, rotate=0, zoom=None, grid=False):
    try:
        from PIL import Image, ImageDraw, ImageOps
    except ImportError:
        return 'Error: image inspection requires Pillow (PIL), which is not installed on the server.'
    try:
        encoded = Image.open(io.BytesIO(raw))
        encoded.load()
        encoded_w, encoded_h = encoded.size
        img = ImageOps.exif_transpose(encoded)
        if img is not encoded:
            encoded.close()
    except Exception as exc:
        logger.error('[FileReader] inspect_image failed to open %s: %s', source_name, exc, exc_info=True)
        return f'Error: Failed to open image: {exc}'

    src_w, src_h = img.size
    crop_wire = None if crop is None else (list(crop) if isinstance(crop, (list, tuple)) else '__invalid__')
    plan = _tail_call('file_reader.plan_image_inspect', {
        'source_name': source_name, 'file_size': len(raw), 'src_w': src_w, 'src_h': src_h,
        'encoded_src_w': encoded_w, 'encoded_src_h': encoded_h, 'mode': img.mode,
        'crop': crop_wire, 'rotate': rotate, 'zoom': zoom, 'grid': bool(grid),
        'max_px': _INSPECT_MAX_PX, 'jpeg_quality': _INSPECT_JPEG_QUALITY,
    }, sanitize=True, strict=False)
    if not plan['ok']:
        return plan['error']

    if plan['rotate']:
        img = img.rotate(-plan['rotate'], expand=True)
    if plan['crop_box'] is not None:
        img = img.crop(tuple(plan['crop_box']))
    elif plan['zoom_crop_box'] is not None:
        img = img.crop(tuple(plan['zoom_crop_box']))
    if plan['resize_to'] is not None:
        img = img.resize(tuple(plan['resize_to']), Image.LANCZOS)

    w, h = img.size
    if plan['grid']:
        try:
            overlay = img.convert('RGBA') if img.mode != 'RGBA' else img.copy()
            draw = ImageDraw.Draw(overlay)
            rgba = (255, 64, 64, 180)
            for t in plan['grid_ticks']:
                draw.line([(t['gx'], 0), (t['gx'], h)], fill=rgba, width=1)
                draw.line([(0, t['gy']), (w, t['gy'])], fill=rgba, width=1)
                draw.text((t['gx'] + 2, 2), t['label'], fill=rgba)
                draw.text((2, t['gy'] + 2), t['label'], fill=rgba)
            img = overlay
        except Exception as exc:
            logger.warning('[FileReader] inspect_image grid overlay failed: %s', exc)

    img.info.pop('icc_profile', None)
    img.info.pop('exif', None)
    if plan['needs_rgb']:
        img = img.convert('RGB')
    try:
        buf = io.BytesIO()
        img.save(buf, format=plan['out_format'], **plan['save_kw'])
    except Exception as exc:
        logger.error('[FileReader] inspect_image encode failed for %s: %s', source_name, exc, exc_info=True)
        return f'Error: Failed to encode inspected image: {exc}'

    out_bytes = buf.getvalue()
    result = plan['result_template']
    result['dataUrl'] = f"data:{plan['mime']};base64,{base64.b64encode(out_bytes).decode('ascii')}"
    result['compressedSize'] = len(out_bytes)
    return result


def _compress_image(raw: bytes, max_kb: int = 1024) -> tuple:
    """Compress image to JPEG, return (bytes, mime, was_compressed)."""
    from PIL import Image, ImageOps

    encoded = Image.open(io.BytesIO(raw))
    encoded.load()
    img = ImageOps.exif_transpose(encoded)
    if img is not encoded:
        encoded.close()
    if img.mode in ('RGBA', 'LA', 'P'):
        bg = Image.new('RGB', img.size, (255, 255, 255))
        if img.mode == 'P':
            img = img.convert('RGBA')
        bg.paste(img, mask=img.split()[-1] if img.mode == 'RGBA' else None)
        img = bg
    img.info.pop('icc_profile', None)
    img.info.pop('exif', None)

    plan = _tail_call('file_reader.plan_compress_steps', {
        'width': img.width, 'height': img.height, 'max_kb': max_kb,
    })
    target_bytes, result = plan['target_bytes'], b''
    for q in plan['qualities']:
        buf = io.BytesIO()
        img.save(buf, format='JPEG', quality=q, optimize=True)
        result = buf.getvalue()
        if len(result) <= target_bytes:
            return result, 'image/jpeg', True
    for nw, nh, q in plan['resize_steps']:
        buf = io.BytesIO()
        img.resize((nw, nh), Image.LANCZOS).save(buf, format='JPEG', quality=q, optimize=True)
        result = buf.getvalue()
        if len(result) <= target_bytes:
            return result, 'image/jpeg', True
    return result, 'image/jpeg', True
