"""Current tab lifecycle and navigation handlers (Rust-backed specs & formatting)."""

from lib.browser import _rust_bridge
from lib.browser.network_evidence import redact_url
from lib.log import get_logger
from lib.tools.result_envelope import typed_tool_error

logger = get_logger(__name__)


def _typed_err(kind: str) -> str:
    spec = _rust_bridge.call('handlers_error_spec', {'kind': kind})
    return typed_tool_error(spec['code'], retryable=bool(spec['retryable']),
                            message=spec['message'], next_action=spec['next_action']).to_envelope_text()


def _result_url_allowed(result, runtime) -> bool:
    if not isinstance(result, dict) or not result.get('url'):
        return False
    try:
        from lib.browser.access import is_read_allowed
        return is_read_allowed(runtime.owner_user_id, result.get('url') or '')
    except Exception as exc:
        logger.debug('read result URL policy check failed closed: %s', exc)
        return False


_invalid_tab_list = lambda: _typed_err('list_tabs_invalid')
_invalid_navigation_result = lambda: _typed_err('navigation_invalid')


def _handle_list_tabs(fn_args, runtime):
    result, error = runtime.send('list_tabs', timeout=15)
    if error:
        return _typed_err('list_tabs_failed')
    if not isinstance(result, list) or not _rust_bridge.call('handlers_validate_tab_list_shape', {'result': result}, sanitize=True):
        return _invalid_tab_list()
    from lib.browser.presentation import BrowserPresentation, page_display_allowed
    pres = BrowserPresentation(runtime.owner_user_id)
    if not pres.available:
        return _typed_err('presentation_unavailable')
    visible, withheld, policy_errors = [], 0, 0
    for t in result:
        allowed = bool(t['url']) and page_display_allowed(runtime.owner_user_id, t['url'])
        if allowed is None:
            policy_errors += 1
        if allowed:
            visible.append({
                'id': t['id'], 'active': bool(t.get('active')), 'automation': bool(t.get('automation')),
                'isClient': bool(t.get('isClient')), 'title': pres.text(t.get('title', '(no title)')), 'url': pres.url(t['url']),
            })
        else:
            withheld += 1
    if policy_errors and not visible:
        return _typed_err('tab_policy_unavailable')
    formatted = _rust_bridge.call('handlers_format_tab_list', {'visible': visible, 'total_raw': len(result), 'withheld': withheld})
    if formatted.get('selected_work_tab') is not None:
        from lib.browser._resolve import remember_work_tab
        remember_work_tab(runtime.route_key, formatted['selected_work_tab'])
    return str(formatted['text'])


def _render_read_result(result, tab_id, *, network_text='', max_chars=50_000, owner_user_id=None):
    try:
        budget = max(0, min(int(max_chars), 50_000))
    except (TypeError, ValueError, OverflowError):
        budget = 50_000
    pres = None
    if owner_user_id is not None:
        from lib.browser.presentation import BrowserPresentation
        pres = BrowserPresentation(owner_user_id)
    bstr = lambda v, lim=budget: ((pres.text(v) if pres else v)[:lim] if isinstance(v, str) else '')
    if isinstance(result, dict):
        if result.get('error'):
            return f'Error: {bstr(result["error"]) or "Browser read failed"}'[:budget]
        elements = result.get('elements')
        if isinstance(elements, list):
            url = (pres.url(result.get('url')) if pres else redact_url(result.get('url')))[:budget]
            projected_els = [({'tag': bstr(el.get('tag'), 80) or '?', 'text': bstr(el.get('text'), 2000)} if isinstance(el, dict) else None)
                             for el in elements[:budget]]
            return str(_rust_bridge.call('handlers_format_render_read_elements', {
                'title': bstr(result.get('title')), 'url': url, 'elements': projected_els, 'budget': budget, 'total_count': len(elements),
            }, sanitize=True))
    return 'Error: browser page content requires unified content collection'[:budget]


def _handle_close_tab(fn_args, runtime):
    spec = _rust_bridge.call('handlers_build_interact_command', {'kind': 'close_tab', 'fn_args': fn_args}, sanitize=True)
    result, error = runtime.send(spec['command'], spec['params'], timeout=int(spec['timeout']))
    if error:
        return f'Error closing tab(s): {error}'
    if isinstance(result, dict) and result.get('closed'):
        from lib.browser._resolve import forget_work_tab
        closed = result['closed']
        for cid in (closed if isinstance(closed, list) else [closed]):
            forget_work_tab(runtime.route_key, cid)
        return f'Closed tab(s): {closed}'
    return _typed_err('close_tab_invalid')


def _handle_navigate(fn_args, runtime):
    from lib.browser._resolve import remember_work_tab, resolve_work_tab
    from lib.browser.presentation import BrowserPresentation, page_display_allowed
    from lib.search.url_access import blocked_url_message

    url = fn_args.get('url')
    if not url:
        return 'Error: url is required.'
    owner = getattr(runtime, 'owner_user_id', None)
    pres = BrowserPresentation(owner)
    display_dest = lambda v: pres.url(v) if (isinstance(v, str) and v and page_display_allowed(owner, v)) else '[destination withheld by policy]'
    refusal = blocked_url_message(url, owner_user_id=int(owner) if owner else None)
    if refusal:
        return refusal
    tab_id = None if fn_args.get('newTab') else resolve_work_tab(fn_args, route_key=runtime.route_key, send=runtime.send)
    is_create = bool(fn_args.get('newTab') or tab_id is None)
    cmd = 'create_tab' if is_create else 'navigate'
    params = ({'url': url, 'active': fn_args.get('active', False), 'waitForLoad': fn_args.get('waitForLoad', True), 'timeoutMs': 20_000}
              if is_create else {'tabId': int(tab_id), 'url': url, 'waitForLoad': fn_args.get('waitForLoad', True)})
    result, error = runtime.send(cmd, params, timeout=35)
    if error:
        return f'Error opening new tab: {error}' if is_create else f'Error navigating tab {tab_id}: {error}'
    if not isinstance(result, dict):
        return _invalid_navigation_result()
    remember_work_tab(runtime.route_key, result.get('id') if is_create else result.get('id', tab_id))
    dest = display_dest(url if is_create else result.get('url', url))
    return str(_rust_bridge.call('handlers_format_navigate', {
        'is_create': is_create, 'tab_id': None if tab_id is None else int(tab_id), 'result': result, 'dest': dest,
    }, sanitize=True))
