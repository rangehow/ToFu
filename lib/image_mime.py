"""Lightweight magic-byte authority for browser-safe image MIME types (pure-Rust backed)."""

from __future__ import annotations

import base64

from lib._core_lib_rust_bridge import call as _rust_call

IMAGE_MIME_MAGICS = {
    b"\x89PNG": "image/png",
    b"\xff\xd8": "image/jpeg",
    b"GIF8": "image/gif",
}


def sniff_image_mime(head: bytes) -> str | None:
    """Return the true image MIME from magic bytes, or ``None``."""
    if not isinstance(head, (bytes, bytearray)):
        return None
    b64 = base64.b64encode(bytes(head[:16])).decode('ascii')
    return _rust_call('img.sniff_mime', {'head_b64': b64})


__all__ = ["IMAGE_MIME_MAGICS", "sniff_image_mime"]
