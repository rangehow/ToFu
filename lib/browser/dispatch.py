"""Strict dispatch boundary for the current browser tool catalogue (Rust-backed)."""

from __future__ import annotations

from collections import OrderedDict
import threading

from lib.browser import _rust_bridge
from lib.browser.handlers import (
    _handle_check, _handle_click, _handle_close_tab, _handle_devtools,
    _handle_execute_js, _handle_get_cookies, _handle_get_history, _handle_list_tabs,
    _handle_navigate, _handle_press_key, _handle_preview_page, _handle_read_page,
    _handle_research_page, _handle_screenshot, _handle_scroll, _handle_select_option,
    _handle_type,
)
from lib.browser.site_tool import site_tool
from lib.browser.tool_runtime import BrowserToolRuntime
from lib.log import get_logger
from lib.tools.result_envelope import typed_tool_error

logger = get_logger(__name__)
__all__ = ['BROWSER_HANDLERS', 'execute_browser_tool', 'normalize_browser_args']

_STICKY_LOCK = threading.Lock()
_STICKY_CLIENTS: OrderedDict[str, str] = OrderedDict()
_STICKY_ID = id(_STICKY_CLIENTS)


def _sticky_capacity() -> int:
    from lib.browser.queue._limits import route_cache_capacity
    return route_cache_capacity()


def _sync_sticky_locked() -> None:
    global _STICKY_ID
    cur_id = id(_STICKY_CLIENTS)
    if cur_id != _STICKY_ID or not _STICKY_CLIENTS:
        _rust_bridge.call('dispatch_sticky_clear')
        _STICKY_ID = cur_id


def _pick_connected_client(owner_user_id, owned):
    with _STICKY_LOCK:
        _sync_sticky_locked()
        chosen = str(_rust_bridge.call('dispatch_sticky_pick', {
            'owner_user_id': str(owner_user_id or ''), 'owned': list(owned),
            'capacity': max(1, int(_sticky_capacity())),
        }, sanitize=True))
        if chosen:
            _STICKY_CLIENTS['__live__'] = chosen
        return chosen


def select_owner_client(owner_user_id, owned, *, preferred: str = '') -> str:
    if preferred and any(str(row.get('client_id') or '') == preferred for row in owned):
        return preferred
    return _pick_connected_client(str(owner_user_id or '').strip(), owned) if owned else ''


def _clear_sticky_clients() -> int:
    with _STICKY_LOCK:
        _STICKY_CLIENTS.clear()
        return int(_rust_bridge.call('dispatch_sticky_clear'))


def normalize_browser_args(fn_args):
    return _rust_bridge.call('dispatch_normalize_args', {'fn_args': fn_args}, sanitize=True)


def _envelope_from_spec(spec: dict) -> str:
    return typed_tool_error(
        spec['code'], retryable=bool(spec['retryable']),
        message=spec['message'], next_action=spec['next_action'],
    ).to_envelope_text()


def _dispatch_error(kind: str) -> str:
    return _envelope_from_spec(_rust_bridge.call('dispatch_error_spec', {'kind': kind}))


def _handle_advanced_tool(fn_name, fn_args, runtime):
    if fn_name not in {'browser_menu_click', 'browser_fill_form'}:
        return f'Error: Unknown browser tool: {fn_name}'
    from lib.browser._resolve import action_receipt, resolve_work_tab, tab_snapshot
    from lib.browser.advanced import fill_form_single_pass, menu_click
    try:
        tab_id = resolve_work_tab(fn_args, route_key=runtime.route_key, send=runtime.send)
        if tab_id is None:
            return ('Error: no tab to act on. Pass tab_id, or call browser_navigate first '
                    '(it opens an automation tab), or pass the id of a tab the user already has open.')
        before = tab_snapshot(tab_id, send=runtime.send)
        if fn_name == 'browser_menu_click':
            result = menu_click(
                tab_id=tab_id, item_text=fn_args.get('item_text', ''),
                target_selector=fn_args.get('target_selector'), target_text=fn_args.get('target_text'),
                via=fn_args.get('via', 'hover'), submenu_item_text=fn_args.get('submenu_text'),
                menu_wait=fn_args.get('menu_wait', 0.5), timeout=fn_args.get('timeout', 5.0), send=runtime.send)
        else:
            result = fill_form_single_pass(
                tab_id=tab_id, fields=fn_args.get('fields', []), submit_selector=fn_args.get('submit_selector'),
                field_delay=fn_args.get('field_delay', 0.2), submit_text=fn_args.get('submit_text'),
                send=runtime.send, owner_user_id=runtime.owner_user_id, project_path=fn_args.get('_projectPath'))
        receipt = action_receipt(tab_id, before, route_key=runtime.route_key, send=runtime.send)
        return str(_rust_bridge.call('dispatch_format_advanced_result', {'fn_name': fn_name, 'result': result, 'receipt': receipt}, sanitize=True))
    except Exception as exc:
        logger.warning('Browser tool %s error: %s', fn_name, exc, exc_info=True)
        return f'{fn_name} error: {exc}'


BROWSER_HANDLERS = {
    'browser_site': site_tool, 'browser_list_tabs': _handle_list_tabs,
    'browser_read_page': _handle_read_page, 'browser_research_page': _handle_research_page,
    'browser_devtools': _handle_devtools, 'browser_execute_js': _handle_execute_js,
    'browser_screenshot': _handle_screenshot, 'browser_check': _handle_check,
    'browser_click': _handle_click, 'browser_select_option': _handle_select_option,
    'browser_type': _handle_type, 'browser_press_key': _handle_press_key,
    'browser_scroll': _handle_scroll, 'browser_navigate': _handle_navigate,
    'browser_close_tab': _handle_close_tab, 'browser_get_cookies': _handle_get_cookies,
    'browser_get_history': _handle_get_history, 'browser_preview_page': _handle_preview_page,
    'browser_menu_click': lambda fn_args, runtime: _handle_advanced_tool('browser_menu_click', fn_args, runtime),
    'browser_fill_form': lambda fn_args, runtime: _handle_advanced_tool('browser_fill_form', fn_args, runtime),
}


def _origin_relative_js_requires_explicit_tab(fn_name: str, fn_args: dict) -> bool:
    return bool(_rust_bridge.call('dispatch_origin_relative_js_requires_tab', {'fn_name': fn_name, 'fn_args': fn_args}, sanitize=True))


def _explicit_browser_tab_error() -> str:
    return _dispatch_error('explicit_tab_required')


def _terminal_access_error(code: str, exc: Exception, *, fn_name: str, fn_args: dict | None) -> str:
    return _envelope_from_spec(_rust_bridge.call('dispatch_terminal_access_error_spec', {
        'code': code, 'exc_message': str(exc), 'domain': str(getattr(exc, 'domain', '') or ''),
        'fn_name': fn_name, 'fn_args': fn_args,
    }, sanitize=True))


def _route_unpinned_client(owner_user_id, owned):
    default = None
    if len(owned) != 1:
        from lib.desktop import device_policy
        try:
            default = device_policy.defaults(owner_user_id).get('browser')
        except Exception as error:
            logger.warning('[Browser] default browser unavailable: %s', error)
    routed = _rust_bridge.call('dispatch_route_unpinned_client', {'owned': list(owned), 'default_client': default}, sanitize=True)
    return (None, _envelope_from_spec(routed['refusal'])) if routed.get('refusal') is not None else (str(routed.get('client_id') or ''), None)


def execute_browser_tool(fn_name, fn_args, *, owner_user_id: str, client_id=None, work_key: str = '',
                         display_metadata: dict | None = None, connection_wait: float = 0, cancellation=None):
    caller_owner = str(owner_user_id or '').strip()
    if not _rust_bridge.call('dispatch_validate_owner', {'owner_user_id': caller_owner}):
        return _dispatch_error('owner_required')
    handler = BROWSER_HANDLERS.get(str(fn_name or ''))
    if handler is None:
        logger.warning('Unknown browser tool requested: %s', fn_name)
        return f'Error: Unknown browser tool: {fn_name}'
    try:
        normalized_args = normalize_browser_args(fn_args)
    except ValueError as exc:
        return f'Error: {exc}'
    if fn_name == 'browser_preview_page':
        if cancellation is not None and cancellation.is_set():
            from lib.llm.llm_errors import AbortedError
            raise AbortedError('Browser preview cancelled before dispatch')
        result = handler(normalized_args) if cancellation is None else handler(normalized_args, cancellation=cancellation)
        if cancellation is not None and cancellation.is_set():
            from lib.tools.result_envelope import tool_result_error
            if tool_result_error(result) is not None or (isinstance(result, str) and result.startswith('Error:')):
                return result
            from lib.llm.llm_errors import AbortedError
            raise AbortedError('Browser preview cancelled before delivery')
        return result
    if _origin_relative_js_requires_explicit_tab(fn_name, normalized_args):
        return _explicit_browser_tab_error()
    from lib.browser.queue import get_connected_clients, wait_for_connected_clients
    owned = get_connected_clients(owner_user_id=caller_owner)
    if connection_wait > 0 and (not owned or (client_id and not any(row['client_id'] == str(client_id) for row in owned))):
        owned = wait_for_connected_clients(owner_user_id=caller_owner, client_id=client_id, timeout=connection_wait, cancellation=cancellation)
    if cancellation is not None and cancellation.is_set():
        from lib.llm.llm_errors import AbortedError
        raise AbortedError('Browser connection wait cancelled')
    if client_id and str(client_id) not in {str(row.get('client_id') or '') for row in owned}:
        return _dispatch_error('client_disconnected')
    if not client_id and owned:
        client_id, refusal = _route_unpinned_client(caller_owner, owned)
        if refusal is not None:
            return refusal
    if not client_id:
        return _dispatch_error('extension_disconnected')
    runtime = BrowserToolRuntime(
        owner_user_id=caller_owner, client_id=str(client_id),
        **({'display_metadata': display_metadata} if display_metadata is not None else {}),
        **({'work_key': work_key} if work_key else {}),
        **({'cancel_event': cancellation} if cancellation is not None else {}),
    )
    if normalized_args.get('tabId') is None and _rust_bridge.call('dispatch_is_working_tab_tool', {'fn_name': str(fn_name)}):
        from lib.browser._resolve import resolve_work_tab
        resolved_tab_id = resolve_work_tab(normalized_args, route_key=runtime.route_key, send=runtime.send)
        if resolved_tab_id is not None:
            normalized_args = {**normalized_args, 'tabId': resolved_tab_id}
    try:
        from lib.browser.access import BrowserAccessDenied, BrowserWriteAuthorizationRequired, browser_tool_access
        browser_tool_access(fn_name, normalized_args, owner_user_id=caller_owner, client_id=runtime.client_id, cancellation=cancellation)
    except BrowserWriteAuthorizationRequired as exc:
        return _terminal_access_error('browser_write_authorization_required', exc, fn_name=fn_name, fn_args=normalized_args)
    except BrowserAccessDenied as exc:
        return _terminal_access_error('browser_access_denied', exc, fn_name=fn_name, fn_args=normalized_args)
    except Exception as exc:
        return f'Error: {exc}'
    return handler(normalized_args, runtime)
