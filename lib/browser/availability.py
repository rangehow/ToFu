"""Owner-scoped browser capability evidence for registry, context and search (Rust-backed)."""
from __future__ import annotations

from collections.abc import Iterable

from . import _rust_bridge


def browser_capability_available(owner_user_id: int) -> bool:
    """Whether this owner's browser family belongs on a Turn's tool surface."""
    if owner_user_id <= 0:
        return False
    from lib.browser.queue import has_retained_client

    try:
        return bool(has_retained_client(owner_user_id=str(owner_user_id)))
    except Exception as exc:
        from lib.log import get_logger
        get_logger(__name__).warning(
            'Browser capability probe failed (%s)', type(exc).__name__)
        return False


def browser_extension_availability(owner_user_id: int) -> dict:
    """Observe only the authenticated owner's usable extension connections."""
    if owner_user_id <= 0:
        state = 'owner_required'
    else:
        from lib.browser.queue import get_connected_clients
        try:
            connected = bool(get_connected_clients(owner_user_id=str(owner_user_id)))
            state = 'connected' if connected else 'disconnected'
        except Exception as exc:
            from lib.log import get_logger
            get_logger(__name__).warning(
                'Browser availability probe failed (%s)', type(exc).__name__)
            state = 'unknown'
    return _rust_bridge.call('availability_extension_payload', {
        'owner_user_id': int(owner_user_id), 'state': state,
    })


def browser_search_availability(
    owner_user_id: int, query: str, namespace: str, catalog_names: Iterable[str],
) -> dict | None:
    """Explain a known extension capability without inventing callable tools."""
    # Pre-check via Rust before lazily importing tool definitions (preserving scope isolation).
    normalized = query.strip().lower().removeprefix('+')
    if not (namespace.strip().lower() == 'browser'
            or 'browser' in normalized or '浏览器' in normalized):
        return None
    from lib.tools.browser import BROWSER_TOOLS, PAGE_PREVIEW_TOOL_NAMES
    from lib.browser.advanced import ADVANCED_BROWSER_TOOLS

    known_names = [
        tool['function']['name'] for tool in (*BROWSER_TOOLS, *ADVANCED_BROWSER_TOOLS)
    ]
    preview_names = list(PAGE_PREVIEW_TOOL_NAMES)
    catalog_list = list(catalog_names)
    # Check if we even need live availability before querying it.
    probe = _rust_bridge.call('availability_search_classify', {
        'query': query,
        'namespace': namespace,
        'catalog_names': catalog_list,
        'known_names': known_names,
        'preview_names': preview_names,
        'base_evidence': None,
    })
    if probe.get('action') != 'need_evidence':
        return None
    base_evidence = browser_extension_availability(owner_user_id)
    res = _rust_bridge.call('availability_search_classify', {
        'query': query,
        'namespace': namespace,
        'catalog_names': catalog_list,
        'known_names': known_names,
        'preview_names': preview_names,
        'base_evidence': base_evidence,
    })
    return res.get('evidence') if res.get('action') == 'evidence' else None
