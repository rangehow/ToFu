"""Projection of a human steer's image attachments for its records and the model (Rust-backed)."""

from __future__ import annotations

from typing import Any, Mapping

from lib.server_boot._tail_bridge import call as _tail_call
from lib.turn_image_transport import legacy_turn_image_payload

MAX_PREVIEW_IMAGES = 9
_CAPTION_UNITS = 200


def steer_preview_images(item: Mapping[str, Any]) -> list[dict[str, Any]]:
    """Project ``item['_user_msg'].images`` into bounded display dicts."""
    if not isinstance(item, Mapping):
        return []
    user_msg = item.get('_user_msg')
    if not isinstance(user_msg, Mapping) or not isinstance(user_msg.get('images'), list):
        return []
    return list(_tail_call(
        'agent_inbox.steer_preview_images',
        {'item': {'_user_msg': {'images': user_msg.get('images')}}},
        sanitize=True,
        strict=False,
    ))


def steer_model_images(item: Mapping[str, Any]) -> list[dict[str, Any]]:
    """The steer's projected images as user-message images for the model."""
    out: list[dict[str, Any]] = []
    for image in steer_preview_images(item):
        if image.get('url'):
            out.append(image)
            continue
        payload = legacy_turn_image_payload(image)
        if payload is not None:
            out.append({**image, 'base64': payload.base64_data, 'mediaType': payload.media_type})
    return out
