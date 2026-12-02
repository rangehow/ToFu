"""lib/image_gen/_errors.py — shared error types and bounded URL image download."""

import base64
import os

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)

_IMAGE_GEN_BASE_DEFAULT = os.environ.get('IMAGE_GEN_BASE_URL', '')
_MAX_GENERATED_IMAGE_BYTES = 32 * 1024 * 1024


class _RateLimitError(Exception):
    """429 rate limit — triggers retry without counting as hard error."""


class _HttpError(Exception):
    """Non-429 HTTP error."""

    def __init__(self, status_code, body, elapsed):
        self.status_code = status_code
        self.body = body
        self.elapsed = elapsed
        super().__init__(f'HTTP {status_code}: {body}')


def _download_image(url: str, default_mime: str = 'image/png') -> tuple:
    """Download an image URL and return (base64_str, mime_type)."""
    try:
        from lib.http_transport.client import http_stream
        logger.info('[ImageGen] Downloading image from URL: %.120s', url)
        raw = bytearray()
        with http_stream('GET', url, timeout=30) as img_resp:
            img_resp.raise_for_status()
            _tail_call('image_gen.validate_declared_length', {
                'declared': img_resp.headers.get('Content-Length'),
                'limit': _MAX_GENERATED_IMAGE_BYTES,
            })
            for chunk in img_resp.iter_content(chunk_size=256 * 1024):
                if not chunk:
                    continue
                if len(raw) + len(chunk) > _MAX_GENERATED_IMAGE_BYTES:
                    raise ValueError(
                        f'generated image stream exceeds {_MAX_GENERATED_IMAGE_BYTES} bytes')
                raw.extend(chunk)
            ct = img_resp.headers.get('Content-Type', '')
        if not raw:
            raise ValueError('generated image download was empty')
        image_b64 = base64.b64encode(raw).decode('ascii')
        mime = _tail_call('image_gen.resolve_download_mime', {
            'content_type': ct, 'url': url, 'default_mime': default_mime,
        })
        logger.info('[ImageGen] Downloaded %d bytes → %d chars b64, mime=%s',
                    len(raw), len(image_b64), mime)
        return image_b64, mime
    except Exception as dl_e:
        logger.error('[ImageGen] Failed to download image from %s: %s', url, dl_e, exc_info=True)
        return None, default_mime
