"""Bounded compatibility transport for historical inline Turn images (pure-Rust backed)."""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
from typing import Any

from lib._core_lib_rust_bridge import call as _rust_call

MAX_TURN_IMAGE_BYTES = 8 * 1024 * 1024
MAX_TURN_IMAGE_ENCODED_CHARS = ((MAX_TURN_IMAGE_BYTES + 2) // 3) * 4
MIN_LAZY_TURN_IMAGE_ENCODED_CHARS = 1024
MAX_TURN_IMAGES = 20


@dataclass(frozen=True, slots=True)
class LegacyTurnImagePayload:
    """One bounded encoded payload and its untrusted declared media type."""

    encoded_source: str
    encoded_start: int
    media_type: str

    @property
    def encoded_length(self) -> int:
        return len(self.encoded_source) - self.encoded_start

    @property
    def base64_data(self) -> str:
        if self.encoded_start == 0:
            return self.encoded_source
        return self.encoded_source[self.encoded_start:]


def legacy_turn_image_payload(image: Any) -> LegacyTurnImagePayload | None:
    """Return a bounded historical inline payload, or ``None`` fail-closed."""
    if not isinstance(image, Mapping):
        return None
    desc = _rust_call(
        'turn_image.legacy_payload_desc',
        {
            'image': {
                k: image.get(k)
                for k in ('base64', 'preview', 'mediaType', 'mimeType')
                if k in image
            }
        },
        sanitize=True,
        strict=False,
    )
    if not isinstance(desc, dict):
        return None
    src = image.get(desc['sourceField'])
    if not isinstance(src, str):
        return None
    return LegacyTurnImagePayload(
        encoded_source=src,
        encoded_start=int(desc['encodedStart']),
        media_type=str(desc['mediaType']),
    )


__all__ = [
    "LegacyTurnImagePayload",
    "MAX_TURN_IMAGES",
    "MAX_TURN_IMAGE_BYTES",
    "MAX_TURN_IMAGE_ENCODED_CHARS",
    "MIN_LAZY_TURN_IMAGE_ENCODED_CHARS",
    "legacy_turn_image_payload",
]
