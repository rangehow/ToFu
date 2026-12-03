"""lib/tools/search.py — Web search & fetch tool definitions (pure-Rust backed)."""

from lib.log import get_logger
from lib.tools import _rust_bridge as _bridge

logger = get_logger(__name__)

_VERTICAL_PURPOSE_MAX_CHARS = 96
WEB_SEARCH_MAX_QUERY_CHARS = 400


def _vertical_domains() -> list[dict]:
    """Capability metadata for every currently-usable vertical domain."""
    try:
        from lib.search.search_runtime import prepare_search_dependency_import
        prepare_search_dependency_import()
        from tofu_search import describe_domains
        return describe_domains()
    except Exception as e:
        logger.warning('[Tools] vertical capability lookup failed: %s', type(e).__name__)
        return []


def _vertical_enum(domains: list[dict]) -> list[str]:
    return ['auto'] + [d['domain'] for d in domains] + ['off']


def _render_vertical_section(domains: list[dict]) -> str:
    """Render a bounded explicit-vertical summary from capability metadata."""
    return str(_bridge.call('search_render_vertical_section', {'domains': list(domains or ())}, sanitize=True))


def build_search_tool() -> dict:
    """Dependency-free baseline for schema inspection and static repair indexing."""
    return _search_tool_schema([])


def search_tool_for_request() -> dict:
    """Compile the live schema using current vertical capability, never import state."""
    return _search_tool_schema(_vertical_domains())


def _search_tool_schema(domains: list[dict]) -> dict:
    return dict(_bridge.call('search_tool_schema', {'domains': list(domains or ())}, sanitize=True))


def build_fetch_url_tool() -> dict:
    """Build the canonical, runtime-state-independent fetch_url schema."""
    return dict(_bridge.call('tool_catalog_static', {'module': 'search_static'})['fetch_url'])


def build_browser_download_url_to_server_tool() -> dict:
    """Build the explicit remote-URL → server-staging contract."""
    return dict(_bridge.call('tool_catalog_static', {'module': 'search_static'})['browser_download'])


FETCH_URL_TOOL = build_fetch_url_tool()
BROWSER_DOWNLOAD_URL_TO_SERVER_TOOL = build_browser_download_url_to_server_tool()


def build_download_url_to_server_tool() -> dict:
    return build_browser_download_url_to_server_tool()


DOWNLOAD_URL_TO_SERVER_TOOL = BROWSER_DOWNLOAD_URL_TO_SERVER_TOOL


def build_update_search_settings_tool() -> dict:
    """Build the update_search_settings tool schema."""
    return dict(_bridge.call('tool_catalog_static', {'module': 'search_static'})['update_search_settings'])


__all__ = [
    'WEB_SEARCH_MAX_QUERY_CHARS',
    'build_search_tool', 'search_tool_for_request',
    'build_fetch_url_tool', 'FETCH_URL_TOOL',
    'build_browser_download_url_to_server_tool', 'BROWSER_DOWNLOAD_URL_TO_SERVER_TOOL',
    'build_download_url_to_server_tool', 'DOWNLOAD_URL_TO_SERVER_TOOL',
    'build_update_search_settings_tool',
]
