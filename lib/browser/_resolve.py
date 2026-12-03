"""Server-side target resolution for the current browser tool surface (Rust-backed)."""

from collections import OrderedDict
import threading
import time

from lib.log import get_logger

from . import _rust_bridge

logger = get_logger(__name__)
__all__ = [
    'remember_work_tab', 'forget_work_tab', 'resolve_work_tab', 'current_work_tab',
    'clear_work_tab_cache', 'resolve_element', 'auto_wait', 'action_receipt',
]

_work_tab_lock = threading.Lock()
_WORK_TAB_TTL_S = 1800.0
_work_tabs: OrderedDict = OrderedDict()
_WORK_TABS_ID = id(_work_tabs)


def _work_tab_capacity() -> int:
    from lib.browser.queue._limits import route_cache_capacity
    return route_cache_capacity()


def _sync_work_tabs_locked() -> None:
    global _WORK_TABS_ID
    cur_id = id(_work_tabs)
    if cur_id != _WORK_TABS_ID or not _work_tabs:
        _rust_bridge.call('resolve_work_tab_clear')
        _WORK_TABS_ID = cur_id


def _route_parts(route_key) -> list:
    if not isinstance(route_key, tuple):
        raise ValueError('browser route_key must carry owner, device and optional work context')
    return list(route_key)


def _normalize_route_key(route_key) -> tuple[str, ...]:
    return tuple(str(p) for p in _rust_bridge.call('resolve_normalize_route_key', {'parts': _route_parts(route_key)}, sanitize=True))


def remember_work_tab(route_key, tab_id):
    if tab_id is None:
        return
    try:
        tid = int(tab_id)
    except (TypeError, ValueError):
        return
    parts, now = _route_parts(route_key), time.monotonic()
    with _work_tab_lock:
        _sync_work_tabs_locked()
        _rust_bridge.call('resolve_work_tab_remember', {
            'parts': parts, 'tab_id': tid, 'now': float(now), 'capacity': max(1, int(_work_tab_capacity())),
        }, sanitize=True)
        _work_tabs['__live__'] = True


def forget_work_tab(route_key, tab_id):
    try:
        tid = int(tab_id)
    except (TypeError, ValueError):
        return
    parts = _route_parts(route_key)
    with _work_tab_lock:
        _sync_work_tabs_locked()
        _rust_bridge.call('resolve_work_tab_forget', {'parts': parts, 'tab_id': tid}, sanitize=True)


def current_work_tab(route_key):
    parts = _route_parts(route_key)
    with _work_tab_lock:
        _sync_work_tabs_locked()
        return _rust_bridge.call('resolve_work_tab_lookup', {
            'parts': parts, 'now': float(time.monotonic()), 'touch_action': False,
        }, sanitize=True)


def clear_work_tab_cache() -> int:
    with _work_tab_lock:
        _work_tabs.clear()
        return int(_rust_bridge.call('resolve_work_tab_clear'))


def resolve_work_tab(fn_args, *, route_key, send):
    explicit = fn_args.get('tabId')
    if explicit is not None:
        try:
            tid = int(explicit)
        except (TypeError, ValueError):
            return None
        remember_work_tab(route_key, tid)
        return tid
    parts = _route_parts(route_key)
    with _work_tab_lock:
        _sync_work_tabs_locked()
        current = _rust_bridge.call('resolve_work_tab_lookup', {
            'parts': parts, 'now': float(time.monotonic()), 'touch_action': True,
        }, sanitize=True)
    if current is not None:
        return current
    try:
        result, error = send('list_tabs', timeout=10)
    except Exception:
        return None
    if error or not isinstance(result, list) or not result:
        return None
    chosen = _rust_bridge.call('resolve_pick_seed_automation_tab', {'tabs': result}, sanitize=True)
    if chosen is None:
        return None
    remember_work_tab(route_key, int(chosen))
    return int(chosen)


def _score_element(el, query, kinds):
    return int(_rust_bridge.call('resolve_score_element', {'el': el, 'query': str(query or ''), 'kinds': str(kinds or 'clickable')}, sanitize=True))


def _candidate_line(el):
    return str(_rust_bridge.call('resolve_candidate_line', {'el': el}, sanitize=True))


def resolve_element(tab_id, query, kinds='clickable', *, send):
    try:
        result, error = send('get_interactive_elements', {'tabId': int(tab_id), 'viewport': False, 'maxElements': 300}, timeout=15)
    except Exception as e:
        logger.warning('resolve_element discovery raised (tab=%s): %s', tab_id, e)
        return None, f'element discovery failed: {e}', []
    if error:
        return None, f'element discovery failed: {error}', []
    elements = (result or {}).get('elements', []) if isinstance(result, dict) else []
    ranked = _rust_bridge.call('resolve_rank_elements', {'elements': elements, 'query': str(query or ''), 'kinds': str(kinds or 'clickable')}, sanitize=True)
    return ranked.get('element'), ranked.get('note'), list(ranked.get('candidates') or ())


def auto_wait(tab_id, selector, *, send, timeout_ms=3000):
    try:
        result, error = send('wait_for_element', {'tabId': int(tab_id), 'selector': selector, 'condition': 'present', 'timeout': timeout_ms}, timeout=timeout_ms / 1000 + 3)
    except Exception:
        return ''
    return str(_rust_bridge.call('resolve_format_auto_wait', {'result': result, 'error': error, 'timeout_ms': int(timeout_ms)}, sanitize=True))


def tab_snapshot(tab_id, *, send):
    try:
        result, error = send('list_tabs', timeout=8)
    except Exception:
        return None, None, None
    if error or not isinstance(result, list):
        return None, None, None
    snap = _rust_bridge.call('resolve_extract_tab_snapshot', {'tabs': result, 'tab_id': int(tab_id)}, sanitize=True)
    return snap.get('title'), snap.get('url'), (set(snap['ids']) if isinstance(snap.get('ids'), list) else None)


def _settle(seconds):
    time.sleep(seconds)


def _unsettled(tab):
    return bool(_rust_bridge.call('resolve_is_unsettled_tab', {'tab': tab}, sanitize=True))


def _pick_new_tabs(before_ids, tabs):
    res = _rust_bridge.call('resolve_pick_new_tabs', {'before_ids': list(before_ids), 'tabs': list(tabs)}, sanitize=True)
    return res.get('chosen'), int(res.get('extras') or 0)


def action_receipt(tab_id, before, *, route_key, send):
    route_key = _normalize_route_key(route_key)
    if not isinstance(before, tuple) or len(before) != 3:
        raise ValueError('browser action snapshot must be a 3-tuple')
    try:
        result, error = send('list_tabs', timeout=8)
    except Exception:
        return ''
    if error or not isinstance(result, list):
        return ''
    before_title, before_url, before_ids = before
    from .presentation import BrowserPresentation, page_display_allowed
    pres = BrowserPresentation(route_key[0])
    disp = lambda t, u: (f'{pres.text(t)} ({pres.url(u)})' if page_display_allowed(route_key[0], u) else '[destination withheld by policy]')
    new_tab_info, displayed_new = None, None
    if before_ids is not None:
        chosen, extras = _pick_new_tabs(before_ids, result)
        if chosen is not None and _unsettled(chosen):
            _settle(1.2)
            try:
                again, err2 = send('list_tabs', timeout=8)
                if not err2 and isinstance(again, list):
                    chosen = next((t for t in again if t.get('id') == chosen.get('id')), chosen)
            except Exception:
                pass
        if chosen is not None:
            nt, nu = chosen.get('title', ''), chosen.get('url', '')
            displayed_new = disp(nt, nu) if (nt or nu) else None
            new_tab_info = {'id': chosen.get('id'), 'title': nt, 'url': nu, 'extras': extras}
    current = next((t for t in result if t.get('id') is not None and str(t.get('id')) == str(tab_id)), None)
    displayed_current, displayed_current_title = None, None
    if current is not None:
        title, url = current.get('title', ''), current.get('url', '')
        if (before_url and url and url != before_url) or (not before_url and url):
            displayed_current = disp(title, url)
        elif before_url and url == before_url and title and before_title and title != before_title:
            displayed_current_title = pres.text(title) if page_display_allowed(route_key[0], url) else '[destination withheld by policy]'
    formatted = _rust_bridge.call('resolve_format_action_receipt', {
        'tab_id': int(tab_id), 'before_title': before_title, 'before_url': before_url,
        'new_tab_info': new_tab_info, 'current_tab': current, 'displayed_new': displayed_new,
        'displayed_current': displayed_current, 'displayed_current_title': displayed_current_title,
    }, sanitize=True)
    if formatted.get('remember_tab') is not None:
        remember_work_tab(route_key, formatted['remember_tab'])
    if formatted.get('forget_tab') is not None:
        forget_work_tab(route_key, formatted['forget_tab'])
    return str(formatted.get('text') or '')
