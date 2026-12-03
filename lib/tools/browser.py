"""Single source of truth for model-facing browser-extension schemas (pure-Rust backed)."""

from lib.browser.content_contract import READ_TARGET_SCHEMA
from lib.log import get_logger
from lib.tools import _rust_bridge as _bridge

logger = get_logger(__name__)

_MAX_SITE_HINTS = 16
_MAX_SITE_DESCRIPTION_CHARS = 4096

_CATALOG = _bridge.call('tool_catalog_browser', {'read_target_schema': READ_TARGET_SCHEMA})
_BROWSER_SITE_PREAMBLE = _CATALOG['preamble']
_TAB_ID_OPT = _CATALOG['tab_id_opt']
_TOOLS = _CATALOG['tools']

BROWSER_TOOL_SITE = _TOOLS['BROWSER_TOOL_SITE']
BROWSER_TOOL_LIST_TABS = _TOOLS['BROWSER_TOOL_LIST_TABS']
BROWSER_TOOL_READ_PAGE = _TOOLS['BROWSER_TOOL_READ_PAGE']
BROWSER_TOOL_RESEARCH_PAGE = _TOOLS['BROWSER_TOOL_RESEARCH_PAGE']
BROWSER_TOOL_EXECUTE_JS = _TOOLS['BROWSER_TOOL_EXECUTE_JS']
BROWSER_TOOL_DEVTOOLS = _TOOLS['BROWSER_TOOL_DEVTOOLS']
BROWSER_TOOL_SCREENSHOT = _TOOLS['BROWSER_TOOL_SCREENSHOT']
BROWSER_TOOL_GET_COOKIES = _TOOLS['BROWSER_TOOL_GET_COOKIES']
BROWSER_TOOL_GET_HISTORY = _TOOLS['BROWSER_TOOL_GET_HISTORY']
BROWSER_TOOL_CLOSE_TAB = _TOOLS['BROWSER_TOOL_CLOSE_TAB']
BROWSER_TOOL_NAVIGATE = _TOOLS['BROWSER_TOOL_NAVIGATE']
BROWSER_TOOL_CLICK = _TOOLS['BROWSER_TOOL_CLICK']
BROWSER_TOOL_TYPE = _TOOLS['BROWSER_TOOL_TYPE']
BROWSER_TOOL_PRESS_KEY = _TOOLS['BROWSER_TOOL_PRESS_KEY']
BROWSER_TOOL_SCROLL = _TOOLS['BROWSER_TOOL_SCROLL']
BROWSER_TOOL_CHECK = _TOOLS['BROWSER_TOOL_CHECK']
BROWSER_TOOL_SELECT_OPTION = _TOOLS['BROWSER_TOOL_SELECT_OPTION']
BROWSER_TOOL_PREVIEW_PAGE = _TOOLS['BROWSER_TOOL_PREVIEW_PAGE']

PAGE_PREVIEW_TOOL_NAMES = frozenset({'browser_preview_page'})
BROWSER_TOOLS = [_TOOLS[name] for name in _CATALOG['order']]
BROWSER_TOOL_NAMES = {tool['function']['name'] for tool in BROWSER_TOOLS}
del _CATALOG, _TOOLS


def browser_site_tool() -> dict:
    """browser_site with a registry-generated routing description."""
    hints: list[str] = []
    try:
        from lib.browser.adapters import list_adapters
        for adapter in list_adapters():
            if adapter.routing_hint:
                hints.append(f'{adapter.name}: {adapter.routing_hint}.')
    except Exception as exc:  # pragma: no cover - defensive
        logger.debug('[Tools] site-hint projection unavailable: %s', exc)
    return dict(_bridge.call('tool_catalog_browser_site_tool', {'hints': hints}))


def browser_tools() -> list[dict]:
    """BROWSER_TOOLS with the site tool's description projected live."""
    return [browser_site_tool() if tool is BROWSER_TOOL_SITE else tool
            for tool in BROWSER_TOOLS]


__all__ = [
    'BROWSER_TOOL_SITE',
    'BROWSER_TOOL_LIST_TABS', 'BROWSER_TOOL_READ_PAGE',
    'BROWSER_TOOL_RESEARCH_PAGE', 'BROWSER_TOOL_DEVTOOLS',
    'BROWSER_TOOL_EXECUTE_JS',
    'BROWSER_TOOL_SCREENSHOT', 'BROWSER_TOOL_CLICK', 'BROWSER_TOOL_TYPE',
    'BROWSER_TOOL_PRESS_KEY', 'BROWSER_TOOL_CHECK', 'BROWSER_TOOL_SELECT_OPTION',
    'BROWSER_TOOL_NAVIGATE', 'BROWSER_TOOL_CLOSE_TAB',
    'BROWSER_TOOL_GET_COOKIES', 'BROWSER_TOOL_GET_HISTORY',
    'BROWSER_TOOL_SCROLL',
    'BROWSER_TOOL_PREVIEW_PAGE', 'PAGE_PREVIEW_TOOL_NAMES',
    'BROWSER_TOOLS', 'BROWSER_TOOL_NAMES',
    'browser_site_tool', 'browser_tools',
]
