"""Page media inventory: a fixed DOM projection, its acceptance and rendering (Rust-backed)."""

from __future__ import annotations

from . import _rust_bridge
from . import network_evidence as net
from .content_contract import CONTENT_RECEIPT_SCHEMA

MEDIA_INVENTORY_MAX_ITEMS = CONTENT_RECEIPT_SCHEMA['properties']['records']['maxItems']


def media_inventory_script() -> str:
    """Return the fixed read-only inventory projection for one page."""
    return str(_rust_bridge.call('media_script'))


MEDIA_ELEMENT_JS = (
    media_inventory_script()
    .split('const bounds = ', 1)[1]
    .split(';', 1)[1]
    .split('\n      const uniqueMatch', 1)[0]
)


def accept_media_inventory(result: dict, *, owner_user_id: str) -> dict:
    """Admit one untrusted inventory whose page URL the caller policy-checked."""
    wire_result = result if isinstance(result, dict) else {}
    urls = _rust_bridge.call(
        'media_extract_urls', {'result': wire_result}, sanitize=True, nonjson_as_null=True,
    )
    allowed_map = {
        url: net._response_allowed(owner_user_id, url) for url in urls
    }
    return _rust_bridge.call(
        'media_accept_inventory',
        {'result': wire_result, 'allowed_map': allowed_map},
        sanitize=True,
        nonjson_as_null=True,
    )


def render_media_inventory(inventory: dict, *, tab_id) -> str:
    """One line per distinct resource plus how to acquire each entry."""
    return str(_rust_bridge.call(
        'media_render_inventory',
        {'inventory': inventory, 'tab_id': tab_id},
        sanitize=True,
        nonjson_as_null=True,
    ))


__all__ = ['MEDIA_ELEMENT_JS', 'MEDIA_INVENTORY_MAX_ITEMS', 'accept_media_inventory',
           'media_inventory_script', 'render_media_inventory']
