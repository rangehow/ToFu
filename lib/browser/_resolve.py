"""Server-side target resolution for the current browser tool surface (Rust-backed)."""

import threading
import time
from collections import OrderedDict
from dataclasses import dataclass

from lib.log import get_logger

from . import _rust_bridge

logger = get_logger(__name__)

__all__ = [
    'remember_work_tab', 'forget_work_tab', 'resolve_work_tab',
    'current_work_tab', 'clear_work_tab_cache', 'resolve_element',
    'auto_wait', 'action_receipt',
]

_work_tab_lock = threading.Lock()
_WORK_TAB_TTL_S = 1800.0


@dataclass(frozen=True, slots=True)
class _WorkTabEntry:
    tab_id: int
    last_action_at: float


_work_tabs: OrderedDict[tuple[str, ...], _WorkTabEntry] = OrderedDict()


def _work_tab_capacity() -> int:
    from lib.browser.queue._limits import route_cache_capacity
    return route_cache_capacity()


def _prune_expired_work_tabs_locked(*, now: float) -> None:
    while _work_tabs:
        _route_key, entry = next(iter(_work_tabs.items()))
        if now - entry.last_action_at < _WORK_TAB_TTL_S:
            return
        _work_tabs.popitem(last=False)


def _lookup_work_tab_locked(
    route_key: tuple[str, ...],
    *,
    now: float,
    touch_action: bool,
) -> int | None:
    entry = _work_tabs.get(route_key)
    if entry is None:
        return None
    if now - entry.last_action_at >= _WORK_TAB_TTL_S:
        _work_tabs.pop(route_key, None)
        return None
    if touch_action:
        _work_tabs.move_to_end(route_key)
        _work_tabs[route_key] = _WorkTabEntry(tab_id=entry.tab_id, last_action_at=now)
    return entry.tab_id


def _normalize_route_key(route_key) -> tuple[str, ...]:
    if not isinstance(route_key, tuple):
        raise ValueError('browser route_key must carry owner, device and optional work context')
    parts = _rust_bridge.call('resolve_normalize_route_key', {'parts': list(route_key)}, sanitize=True)
    return tuple(str(p) for p in parts)


def remember_work_tab(route_key, tab_id):
    """Record the tab a tool just acted on (or created)."""
    if tab_id is None:
        return
    try:
        tab_id = int(tab_id)
    except (TypeError, ValueError):
        logger.debug('Non-numeric work tab id ignored: %s', tab_id)
        return
    route_key = _normalize_route_key(route_key)
    now = time.monotonic()
    with _work_tab_lock:
        _prune_expired_work_tabs_locked(now=now)
        _work_tabs.pop(route_key, None)
        _work_tabs[route_key] = _WorkTabEntry(tab_id=tab_id, last_action_at=now)
        capacity = max(1, int(_work_tab_capacity()))
        while len(_work_tabs) > capacity:
            _work_tabs.popitem(last=False)


def forget_work_tab(route_key, tab_id):
    """Drop the remembered tab if it is the one being closed."""
    try:
        tab_id = int(tab_id)
    except (TypeError, ValueError) as e:
        logger.debug('Non-numeric work tab id ignored on forget: %s (%s)', tab_id, e)
        return
    route_key = _normalize_route_key(route_key)
    with _work_tab_lock:
        entry = _work_tabs.get(route_key)
        if entry is not None and entry.tab_id == tab_id:
            _work_tabs.pop(route_key, None)


def current_work_tab(route_key):
    """Return the remembered working-tab id (int) or None — no bridge call."""
    route_key = _normalize_route_key(route_key)
    with _work_tab_lock:
        return _lookup_work_tab_locked(route_key, now=time.monotonic(), touch_action=False)


def clear_work_tab_cache() -> int:
    """Release reconstructible route memory; return entries removed."""
    with _work_tab_lock:
        dropped = len(_work_tabs)
        _work_tabs.clear()
        return dropped


def resolve_work_tab(fn_args, *, route_key, send):
    """Resolve which tab this call should act on. Returns int tab id or None."""
    explicit = fn_args.get('tabId')
    if explicit is not None:
        try:
            tab_id = int(explicit)
        except (TypeError, ValueError) as e:
            logger.debug('Non-numeric explicit tabId ignored: %s (%s)', explicit, e)
            return None
        remember_work_tab(route_key, tab_id)
        return tab_id
    route_key = _normalize_route_key(route_key)
    with _work_tab_lock:
        current = _lookup_work_tab_locked(route_key, now=time.monotonic(), touch_action=True)
    if current is not None:
        return current
    try:
        result, error = send('list_tabs', timeout=10)
    except Exception as e:
        logger.debug('work-tab seed list_tabs raised: %s', e)
        return None
    if error or not isinstance(result, list) or not result:
        return None
    chosen = _rust_bridge.call('resolve_pick_seed_automation_tab', {'tabs': result}, sanitize=True)
    if chosen is None:
        return None
    remember_work_tab(route_key, int(chosen))
    return int(chosen)


def _score_element(el, query, kinds):
    return int(_rust_bridge.call('resolve_score_element', {
        'el': el, 'query': str(query or ''), 'kinds': str(kinds or 'clickable'),
    }, sanitize=True))


def _candidate_line(el):
    return str(_rust_bridge.call('resolve_candidate_line', {'el': el}, sanitize=True))


def resolve_element(tab_id, query, kinds='clickable', *, send):
    """Resolve a natural-language target to a concrete element."""
    try:
        result, error = send('get_interactive_elements', {
            'tabId': int(tab_id), 'viewport': False, 'maxElements': 300,
        }, timeout=15)
    except Exception as e:
        logger.warning('resolve_element discovery raised (tab=%s): %s', tab_id, e)
        return None, f'element discovery failed: {e}', []
    if error:
        return None, f'element discovery failed: {error}', []
    elements = (result or {}).get('elements', []) if isinstance(result, dict) else []
    ranked = _rust_bridge.call('resolve_rank_elements', {
        'elements': elements, 'query': str(query or ''), 'kinds': str(kinds or 'clickable'),
    }, sanitize=True)
    return ranked.get('element'), ranked.get('note'), list(ranked.get('candidates') or ())


def auto_wait(tab_id, selector, *, send, timeout_ms=3000):
    """Wait briefly for the selector to exist before acting on it."""
    try:
        result, error = send('wait_for_element', {
            'tabId': int(tab_id), 'selector': selector,
            'condition': 'present', 'timeout': timeout_ms,
        }, timeout=timeout_ms / 1000 + 3)
    except Exception as e:
        logger.debug('auto_wait raised (tab=%s selector=%s): %s', tab_id, selector, e)
        return ''
    if error:
        return f' [pre-action wait failed: {error}]'
    if isinstance(result, dict) and (result.get('found') or result.get('success')):
        return ''
    return f' [element not present after {timeout_ms}ms wait — acted anyway]'


def tab_snapshot(tab_id, *, send):
    """Pre-action snapshot: ``(title, url, tab-id set)``."""
    title, url = None, None
    try:
        result, error = send('list_tabs', timeout=8)
    except Exception as e:
        logger.debug('tab_snapshot list_tabs raised (tab=%s): %s', tab_id, e)
        return title, url, None
    if error or not isinstance(result, list):
        return title, url, None
    for t in result:
        if t.get('id') is not None and str(t.get('id')) == str(tab_id):
            title = t.get('title') or title
            url = t.get('url') or url
            break
    ids = {t.get('id') for t in result if t.get('id') is not None}
    return title, url, ids


def _settle(seconds):
    """Sleep seam for the new-tab settle retry (tests patch this)."""
    time.sleep(seconds)


def _unsettled(tab):
    return bool(_rust_bridge.call('resolve_is_unsettled_tab', {'tab': tab}, sanitize=True))


def _pick_new_tabs(before_ids, tabs):
    res = _rust_bridge.call('resolve_pick_new_tabs', {
        'before_ids': list(before_ids), 'tabs': list(tabs),
    }, sanitize=True)
    return res.get('chosen'), int(res.get('extras') or 0)


def action_receipt(tab_id, before, *, route_key, send):
    """One-line post-action page-state delta."""
    route_key = _normalize_route_key(route_key)
    if not isinstance(before, tuple) or len(before) != 3:
        raise ValueError('browser action snapshot must be a 3-tuple')
    try:
        result, error = send('list_tabs', timeout=8)
    except Exception as e:
        logger.debug('action_receipt list_tabs raised (tab=%s): %s', tab_id, e)
        return ''
    if error or not isinstance(result, list):
        return ''
    before_title, before_url, before_ids = before
    from .presentation import BrowserPresentation, page_display_allowed
    presentation = BrowserPresentation(route_key[0])

    def display_destination(title, url):
        if not page_display_allowed(route_key[0], url):
            return '[destination withheld by policy]'
        return f'{presentation.text(title)} ({presentation.url(url)})'

    new_tab_info = None
    displayed_new = None
    if before_ids is not None:
        chosen, extras = _pick_new_tabs(before_ids, result)
        if chosen is not None and _unsettled(chosen):
            _settle(1.2)
            try:
                again, err2 = send('list_tabs', timeout=8)
            except Exception as e:
                logger.debug('action_receipt settle re-list raised: %s', e)
                again, err2 = None, 'settle re-list raised'
            if not err2 and isinstance(again, list):
                refresh = next((t for t in again if t.get('id') == chosen.get('id')), None)
                if refresh is not None:
                    chosen = refresh
        if chosen is not None:
            new_title, new_url = chosen.get('title', ''), chosen.get('url', '')
            if new_title or new_url:
                displayed_new = display_destination(new_title, new_url)
            new_tab_info = {
                'id': chosen.get('id'),
                'title': new_title,
                'url': new_url,
                'extras': extras,
            }

    current = next(
        (t for t in result if t.get('id') is not None and str(t.get('id')) == str(tab_id)),
        None,
    )
    displayed_current = None
    displayed_current_title = None
    if current is not None:
        title, url = current.get('title', ''), current.get('url', '')
        if (before_url and url and url != before_url) or (not before_url and url):
            displayed_current = display_destination(title, url)
        elif before_url and url == before_url and title and before_title and title != before_title:
            displayed_current_title = (
                presentation.text(title)
                if page_display_allowed(route_key[0], url)
                else '[destination withheld by policy]'
            )

    formatted = _rust_bridge.call('resolve_format_action_receipt', {
        'tab_id': int(tab_id),
        'before_title': before_title,
        'before_url': before_url,
        'new_tab_info': new_tab_info,
        'current_tab': current,
        'displayed_new': displayed_new,
        'displayed_current': displayed_current,
        'displayed_current_title': displayed_current_title,
    }, sanitize=True)
    if formatted.get('remember_tab') is not None:
        remember_work_tab(route_key, formatted['remember_tab'])
    if formatted.get('forget_tab') is not None:
        forget_work_tab(route_key, formatted['forget_tab'])
    return str(formatted.get('text') or '')
