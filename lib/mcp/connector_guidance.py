"""Setup guidance for curated MCP connectors an owner cannot use yet."""
from __future__ import annotations

from collections.abc import Iterable

from lib.log import get_logger
from lib.mcp.config import load_mcp_config
from lib.mcp.registry import CatalogEntry, get_catalog
from lib.tool_results import _rust_bridge

logger = get_logger(__name__)

_NOT_INSTALLED = 'not_installed'
_DISABLED = 'disabled'
_INSTALLED = 'installed'


def _owner_id(value) -> int:
    try:
        owner = int(value or 0)
    except (TypeError, ValueError):
        return 0
    return owner if owner > 0 else 0


def _load_owner_config(owner_user_id: int) -> dict | None:
    try:
        config = load_mcp_config(user_id=owner_user_id)
    except Exception as exc:
        logger.warning('[MCP:Guidance] owner MCP configuration unreadable (%s)',
                       type(exc).__name__)
        return None
    return config if isinstance(config, dict) else None


def connector_search_availability(
    owner_user_id: int, query: str, namespace: str,
    usable_namespaces: Iterable[str],
) -> list[dict]:
    """Explain curated connectors a search names but this task cannot call."""
    owner = _owner_id(owner_user_id)
    if not owner:
        return []
    named = _rust_bridge.call('mcp_connector_named_entries', {
        'catalog': get_catalog(),
        'query': str(query or ''),
        'namespace': str(namespace or ''),
        'usable_namespaces': [str(v) for v in usable_namespaces],
    }, strict=False)
    if not named:
        return []
    config = _load_owner_config(owner)
    if config is None:
        return []
    return list(_rust_bridge.call('mcp_connector_search_evidence', {
        'named': named,
        'config': config,
    }, strict=False))


def connector_for_document_url(url: str) -> CatalogEntry | None:
    """Return the catalog connector that owns this document link, if any."""
    return _rust_bridge.call('mcp_connector_for_document_url', {
        'url': str(url or ''),
        'catalog': get_catalog(),
    }, strict=False)


def document_link_guidance(owner_user_id, url: str) -> str | None:
    """Answer a connector-only document link instead of its login page."""
    entry = connector_for_document_url(url)
    owner = _owner_id(owner_user_id)
    if entry is None or not owner:
        return None
    config = _load_owner_config(owner)
    if config is None:
        return None
    return _rust_bridge.call('mcp_document_link_guidance', {
        'entry': entry,
        'url': str(url or ''),
        'config': config,
    }, strict=False)


__all__ = [
    'connector_for_document_url',
    'connector_search_availability',
    'document_link_guidance',
]
