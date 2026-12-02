"""Id → human-readable name cache for MCP tools (pure-Rust bounded LRU backed)."""

from __future__ import annotations

from runtime_guards import resolve_resource_budget

from lib.log import get_logger
from lib.tool_results import _rust_bridge

logger = get_logger(__name__)

__all__ = [
    'get_project_name',
    'set_project_name',
    'get_doc_title',
    'set_doc_title',
    'get_project_url',
    'get_doc_url',
    'ingest_tool_result',
    'clear_cache',
]

_MAX_ENTRIES = resolve_resource_budget('TOFU_MCP_DISPLAY_CACHE_ENTRIES', maximum=2000)
_MAX_LABEL_CHARS = 512
_MAX_INGEST_CHARS = 65536
_MAX_INGEST_NODES = 256
_MAX_INGEST_DEPTH = 8
_DEFAULT_OVERLEAF_BASE = 'https://www.overleaf.com'


def _owner(user_id):
    from lib.identity import require_user_id
    return require_user_id(user_id, context='MCP display cache owner')


def _default_xuecheng_base() -> str:
    from lib.mcp.registry import get_catalog_entry
    reader = (get_catalog_entry('xuecheng') or {}).get('document_reader') or {}
    return str(reader.get('base_url') or '')


def get_project_name(project_id: str, *, user_id=None) -> str:
    owner = _owner(user_id) if user_id is not None else None
    return str(_rust_bridge.call('mcp_names_get_project_name', {
        'owner': owner,
        'project_id': project_id,
    }, strict=False))


def set_project_name(project_id: str, name: str, *, user_id) -> None:
    _rust_bridge.call('mcp_names_set_project_name', {
        'owner': _owner(user_id),
        'project_id': project_id,
        'name': name[:_MAX_LABEL_CHARS] if isinstance(name, str) else name,
        'capacity': int(_MAX_ENTRIES),
    }, strict=False)


def get_doc_title(content_id, *, user_id=None) -> str:
    owner = _owner(user_id) if user_id is not None else None
    return str(_rust_bridge.call('mcp_names_get_doc_title', {
        'owner': owner,
        'content_id': content_id,
    }, strict=False))


def set_doc_title(content_id, title: str, *, user_id) -> None:
    _rust_bridge.call('mcp_names_set_doc_title', {
        'owner': _owner(user_id),
        'content_id': content_id,
        'title': title[:_MAX_LABEL_CHARS] if isinstance(title, str) else title,
        'capacity': int(_MAX_ENTRIES),
    }, strict=False)


def get_project_url(project_id: str, *, user_id=None) -> str:
    owner = _owner(user_id) if user_id is not None else None
    return str(_rust_bridge.call('mcp_names_get_project_url', {
        'owner': owner,
        'project_id': project_id,
    }, strict=False))


def get_doc_url(content_id, *, user_id=None) -> str:
    owner = _owner(user_id) if user_id is not None else None
    return str(_rust_bridge.call('mcp_names_get_doc_url', {
        'owner': owner,
        'content_id': content_id,
        'default_base': _default_xuecheng_base(),
    }, strict=False))


def clear_cache(*, user_id=None) -> None:
    """Drop one owner's reconstructible projection, or all state for tests."""
    owner = _owner(user_id) if user_id is not None else None
    _rust_bridge.call('mcp_names_clear', {'owner': owner})


def _safe_base(value) -> str:
    return str(_rust_bridge.call('mcp_names_safe_base', {'value': value}, strict=False))


def _extract_doc_id(val) -> str:
    return str(_rust_bridge.call('mcp_names_extract_doc_id', {'value': val}, strict=False))


def ingest_tool_result(fn_name: str, fn_args: dict | None, tool_content, *, user_id) -> int:
    """Harvest id → name mappings from an MCP tool result."""
    owner = _owner(user_id)
    if not isinstance(fn_name, str) or len(fn_name) > 256:
        return 0
    if isinstance(tool_content, str):
        tool_content = tool_content[:_MAX_INGEST_CHARS]
    learned = int(_rust_bridge.call('mcp_names_ingest', {
        'owner': owner,
        'fn_name': fn_name,
        'fn_args': fn_args if isinstance(fn_args, dict) else None,
        'tool_content': tool_content,
        'capacity': int(_MAX_ENTRIES),
    }, strict=False))
    if learned:
        logger.debug('[McpNames] %s learned %d names', fn_name, learned)
    return learned
