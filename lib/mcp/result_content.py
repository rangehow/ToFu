"""Runtime-only MCP carrier: display is never the canonical document or media."""
from __future__ import annotations

from typing import TypedDict

from lib.tool_results import _rust_bridge

MAX_MCP_CONTENT_BLOCKS = 1024
MAX_MCP_IMAGES_PER_TURN = 20
MAX_MCP_IMAGE_BYTES = 8 * 1024 * 1024
MAX_MCP_IMAGE_TOTAL_BYTES = 40 * 1024 * 1024
_ALLOWED_IMAGE_MIME_TYPES = {'image/png', 'image/jpeg', 'image/gif', 'image/webp', 'image/bmp'}


def safe_field_text(value, default=''):
    """Do not invoke SDK __str__/repr on untrusted metadata."""
    return value[:2048] if isinstance(value, str) else default


class MCPImageContent(TypedDict, total=False):
    data: str
    mimeType: str
    sourceOrdinal: int
    status: str
    reason: str
    caption: str


class MCPToolResult(str):
    """String serialization is display-only; attributes are runtime payloads."""

    def __new__(cls, text, *, image_contents=(), structured_json=None,
                document_text=None, document_error=None, is_error=False,
                content_blocks=(), retention_error=None):
        value = super().__new__(cls, text)
        value.image_contents = tuple(image_contents)
        value.structured_json = structured_json
        value.document_text = document_text
        value.document_error = document_error
        value.retention_error = retention_error
        value.is_error = is_error
        value.content_blocks = tuple(content_blocks)
        value.media_refs = ()
        return value


def block_field(block, name, default=None):
    return block.get(name, default) if isinstance(block, dict) else getattr(block, name, default)


def _serialize_blocks(content) -> tuple[list[dict], int | None]:
    total_len = len(content) if isinstance(content, (list, tuple)) else None
    serialized: list[dict] = []
    for ordinal, block in enumerate(content):
        if ordinal > MAX_MCP_CONTENT_BLOCKS:
            break
        kind = safe_field_text(block_field(block, 'type'), 'unknown')
        item: dict = {'type': kind}
        for key in ('data', 'mimeType', 'mime_type', 'caption', 'text', 'uri'):
            val = block_field(block, key)
            if isinstance(val, str):
                item[key] = val
        if kind == 'resource':
            res = block_field(block, 'resource', {})
            res_dict: dict = {}
            for key in ('text', 'uri'):
                val = block_field(res, key)
                if isinstance(val, str):
                    res_dict[key] = val
            if block_field(res, 'blob') is not None:
                res_dict['blob'] = True
            item['resource'] = res_dict
        serialized.append(item)
    return serialized, total_len


def bounded_content_blocks(result, *, max_bytes):
    """Bound aggregate text before joins/copies; return one loss receipt."""
    content = block_field(result, 'content', ()) or ()
    serialized, total_len = _serialize_blocks(content)
    res = _rust_bridge.call('mcp_bounded_content_blocks', {
        'content': serialized,
        'max_bytes': int(max_bytes),
        'total_len': total_len,
    }, strict=False)
    return list(res['blocks']), res.get('loss')


def extract_mcp_image_contents(result):
    """Bound native data before decoding; rejected blocks remain explicit."""
    content = block_field(result, 'content', ()) or ()
    serialized, _ = _serialize_blocks(content)
    images = _rust_bridge.call('mcp_extract_image_contents', {'content': serialized}, strict=False)
    return tuple(images)


__all__ = ['MAX_MCP_IMAGES_PER_TURN', 'MAX_MCP_IMAGE_BYTES',
           'MAX_MCP_IMAGE_TOTAL_BYTES', 'MCPImageContent', 'MCPToolResult',
           'extract_mcp_image_contents', 'block_field']
