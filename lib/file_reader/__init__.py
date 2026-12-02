"""lib/file_reader/ — Read arbitrary local files: images, PDFs, Office docs, text (Rust-backed)."""

from lib.log import get_logger

from ._docs import _read_office, _read_pdf, _read_text, render_text_bytes, video_reader_hint
from ._image import (
    _IMAGE_MAGICS, _INSPECT_JPEG_QUALITY, _INSPECT_MAX_PX,
    _compress_image, _read_image, inspect_image_bytes, inspect_image_file,
)
from ._router import (
    IMAGE_EXTENSIONS, OFFICE_EXTENSIONS, PDF_EXTENSIONS,
    SUPPORTED_EXTENSIONS, TEXT_EXTENSIONS, _EXT_MIME, read_local_file,
)

logger = get_logger(__name__)

__all__ = ['read_local_file', 'inspect_image_file', 'inspect_image_bytes',
           'IMAGE_EXTENSIONS', 'SUPPORTED_EXTENSIONS']
