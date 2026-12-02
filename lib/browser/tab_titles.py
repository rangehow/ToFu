"""Display-side cache of browser tab titles (Rust-backed)."""

from __future__ import annotations

import time

from lib.log import get_logger

from . import _rust_bridge

logger = get_logger(__name__)

__all__ = ['ingest_tab_list', 'tab_title', 'work_tab_title']

# Kept solely so tests monkeypatching ``tab_titles._tabs`` can seed or reset
# the Rust-owned cache without duplicating any lookup/eviction logic in Python.
_tabs: dict[tuple[str, str], dict[int, tuple[str, object, float]]] = {}
_SYNCED_TABS_ID = id(_tabs)


def _sync_tabs_if_replaced() -> None:
    global _SYNCED_TABS_ID
    cur_id = id(_tabs)
    if cur_id == _SYNCED_TABS_ID:
        return
    entries: list[dict[str, object]] = []
    if isinstance(_tabs, dict):
        for route, table in _tabs.items():
            if not (isinstance(route, tuple) and len(route) == 2 and isinstance(table, dict)):
                continue
            owner, client_id = route
            for tab_id, row in table.items():
                if not (isinstance(row, tuple) and len(row) == 3):
                    continue
                try:
                    tid = int(tab_id)
                    seen_at = float(row[2])
                except (TypeError, ValueError):
                    continue
                entries.append({
                    'owner': '' if owner is None else str(owner),
                    'client_id': '' if client_id is None else str(client_id),
                    'tab_id': tid,
                    'title': '' if row[0] is None else str(row[0]),
                    'url': None if row[1] is None else str(row[1]),
                    'seen_at': seen_at,
                })
    _rust_bridge.call('tab_titles_replace_all', {'entries': entries}, sanitize=True)
    _SYNCED_TABS_ID = cur_id


def ingest_tab_list(owner_user_id, client_id, tabs) -> None:
    """Record one ``list_tabs`` sighting for later label lookups."""
    _sync_tabs_if_replaced()
    if not isinstance(tabs, list):
        return
    _rust_bridge.call('tab_titles_ingest', {
        'owner_user_id': '' if owner_user_id is None else str(owner_user_id),
        'client_id': '' if client_id is None else str(client_id),
        'tabs': tabs,
        'now': time.time(),
    }, sanitize=True)


def tab_title(owner_user_id, tab_id, *, client_ids) -> str:
    """Title of ``tab_id`` when exactly one candidate device reports one."""
    _sync_tabs_if_replaced()
    try:
        wanted = int(tab_id)
    except (TypeError, ValueError):
        return ''
    owner = str(owner_user_id or '').strip()
    candidates = _rust_bridge.call('tab_titles_lookup_tab', {
        'owner_user_id': owner,
        'tab_id': wanted,
        'client_ids': [str(c or '') for c in (client_ids or ())],
        'now': time.time(),
    })
    if not candidates:
        return ''
    from .presentation import page_display_allowed
    titles: set[str] = set()
    for row in candidates:
        if not page_display_allowed(owner, row['url']):
            return ''
        titles.add(str(row['title']))
    return titles.pop() if len(titles) == 1 else ''


def work_tab_title(owner_user_id, *, client_ids, work_key='') -> tuple[int | None, str]:
    """(tab_id, title) of the owner's remembered working tab, when unique."""
    _sync_tabs_if_replaced()
    owner = str(owner_user_id or '').strip()
    if not owner:
        return None, ''
    from lib.browser._resolve import current_work_tab
    client_tabs: list[list] = []
    for cid in client_ids or ():
        client = str(cid or '').strip()
        if not client:
            continue
        try:
            route = (owner, client, str(work_key)) if work_key else (owner, client)
            tab_id = current_work_tab(route)
        except ValueError:
            continue
        if tab_id is not None:
            client_tabs.append([client, int(tab_id)])
    if not client_tabs:
        return None, ''
    candidates = _rust_bridge.call('tab_titles_lookup_work_tab', {
        'owner_user_id': owner,
        'client_tabs': client_tabs,
        'now': time.time(),
    })
    if not candidates:
        return None, ''
    from .presentation import page_display_allowed
    found: dict[str, int] = {}
    for row in candidates:
        if not page_display_allowed(owner, row['url']):
            return None, ''
        found[str(row['title'])] = int(row['tab_id'])
    if len(found) == 1:
        title, tab_id = next(iter(found.items()))
        return tab_id, title
    return None, ''


def _reset_for_tests() -> None:
    global _SYNCED_TABS_ID
    if isinstance(_tabs, dict):
        _tabs.clear()
    _SYNCED_TABS_ID = id(_tabs)
    _rust_bridge.call('tab_titles_reset')
