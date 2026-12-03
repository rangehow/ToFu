"""Resolve one page element to an exact browser-owned download URL (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass

from lib.browser import _rust_bridge
from lib.browser._resolve import forget_work_tab, resolve_element, resolve_work_tab
from lib.browser.access import BrowserAccessDenied, browser_tool_access
from lib.browser.tool_runtime import BrowserToolRuntime


@dataclass(frozen=True)
class BrowserDownloadTargetError(RuntimeError):
    code: str
    message: str
    retryable: bool
    next_action: str

    def __str__(self) -> str:
        return self.message


def _retarget_download_if_tab_gone(note, tab_id, fn_args, runtime):
    if fn_args.get('tabId') is not None or not note or not _rust_bridge.call('handlers_tab_gone_matches', {'note': str(note)}):
        return None
    forget_work_tab(runtime.route_key, tab_id)
    retry_tab = resolve_work_tab({}, route_key=runtime.route_key, send=runtime.send)
    return retry_tab if (retry_tab is not None and retry_tab != tab_id) else None


def _owned_client(owner_user_id: str, requested_client_id: str) -> str:
    from lib.browser.queue import get_connected_clients
    return str(_rust_bridge.call('download_select_owned_client', {
        'clients': list(get_connected_clients(owner_user_id=owner_user_id)),
        'requested_client_id': str(requested_client_id or ''),
    }, sanitize=True))


def _link_reader_script(selector: str, *, exact: bool = True) -> str:
    return str(_rust_bridge.call('download_link_reader_script', {'selector': str(selector or ''), 'exact': bool(exact)}))


def _check_tab_read_access(tab_id: int, owner: str, client_id: str) -> None:
    try:
        browser_tool_access('browser_read_page', {'tabId': tab_id}, owner_user_id=owner, client_id=client_id)
    except BrowserAccessDenied as exc:
        try:
            _rust_bridge.call('download_stage_error', {'stage': 'access_denied'})
        except BrowserDownloadTargetError as derr:
            raise derr from exc


def resolve_browser_download_element(*, owner_user_id: str, client_id: str = '', tab_id: object = None,
                                     text: str = '', selector: str = '') -> tuple[str, str]:
    validated = _rust_bridge.call('download_validate_target_inputs', {
        'owner_user_id': str(owner_user_id or ''), 'text': str(text or ''), 'selector': str(selector or ''),
    })
    owner = str(validated['owner'])
    selected_client = _owned_client(owner, str(client_id or '').strip())
    runtime = BrowserToolRuntime(owner_user_id=owner, client_id=selected_client)
    args = {'tabId': tab_id} if tab_id is not None else {}
    resolved_tab = resolve_work_tab(args, route_key=runtime.route_key, send=runtime.send)
    if resolved_tab is None:
        _rust_bridge.call('download_stage_error', {'stage': 'tab_unavailable'})
    _check_tab_read_access(resolved_tab, owner, selected_client)

    chosen_selector, exact_selector, query = str(validated['selector']), bool(validated['exact_selector']), str(validated['query'])
    if not chosen_selector:
        element, note, candidates = resolve_element(resolved_tab, query, 'clickable', send=runtime.send)
        if element is None:
            retry_tab = _retarget_download_if_tab_gone(note, resolved_tab, args, runtime)
            if retry_tab is not None:
                _check_tab_read_access(retry_tab, owner, selected_client)
                resolved_tab = retry_tab
                element, note, candidates = resolve_element(resolved_tab, query, 'clickable', send=runtime.send)
        if element is None:
            _rust_bridge.call('download_stage_error', {
                'stage': 'target_ambiguous', 'query': query, 'note': str(note or ''), 'candidates': list(candidates or ()),
            })
        chosen_selector = str(_rust_bridge.call('download_check_resolved_element', {'element': element, 'query': query}, sanitize=True))

    result, error = runtime.send('execute_js', {'tabId': resolved_tab, 'code': _link_reader_script(chosen_selector, exact=exact_selector)}, timeout=10)
    target_url = str(_rust_bridge.call('download_classify_link_reader', {'result': result, 'error': error}, sanitize=True))
    return target_url, selected_client


__all__ = ['BrowserDownloadTargetError', 'resolve_browser_download_element']
