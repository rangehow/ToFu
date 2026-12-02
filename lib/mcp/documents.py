"""Bounded JSON documents at the MCP result boundary."""
from __future__ import annotations

from lib.tool_results import _rust_bridge

from .types import MCP_MAX_DOCUMENT_BYTES, MCP_MAX_DOCUMENT_DEPTH, MCP_MAX_DOCUMENT_NODES


class MCPDocumentError(ValueError):
    """A complete, bounded JSON result could not be recovered."""


def encode_document(value, *, max_bytes=MCP_MAX_DOCUMENT_BYTES):
    """Validate before serialization so nested/large SDK values stay bounded."""
    try:
        return str(_rust_bridge.call('mcp_encode_document', {
            'value': value,
            'max_bytes': int(max_bytes),
        }))
    except MCPDocumentError:
        raise
    except UnicodeEncodeError as exc:
        raise MCPDocumentError('MCP document contains invalid text') from exc
    except RecursionError as exc:
        raise MCPDocumentError('MCP document exceeds its structure limit') from exc
    except (TypeError, ValueError) as exc:
        raise MCPDocumentError('MCP document contains a non-JSON value') from exc


def structured_document(result):
    """Return the SDK payload across v1/v2 field spellings, without copying it."""
    for name in ('structured_content', 'structuredContent'):
        value = result.get(name) if isinstance(result, dict) else getattr(result, name, None)
        if value is not None:
            return value
    return None


def decode_document(result):
    """Prefer typed content; legacy compatibility accepts exact JSON only."""
    if getattr(result, 'is_error', False):
        raise MCPDocumentError('MCP tool returned an error')
    if getattr(result, 'document_error', None):
        raise MCPDocumentError(result.document_error)
    raw = getattr(result, 'structured_json', None)
    if raw is None:
        raw = getattr(result, 'document_text', None)
    if raw is None:
        raw = str(result)
    if len(raw) > MCP_MAX_DOCUMENT_BYTES:
        raise MCPDocumentError('MCP document exceeds its byte limit')
    try:
        raw.encode('utf-8')
    except UnicodeError as exc:
        raise MCPDocumentError('MCP tool did not return a complete JSON document') from exc
    return _rust_bridge.call('mcp_decode_document', {'raw': raw})
