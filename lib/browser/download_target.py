"""Resolve one page element to an exact browser-owned download URL (Rust-backed)."""

from __future__ import annotations

import re
from dataclasses import dataclass

from lib.browser import _rust_bridge
from lib.browser._resolve import forget_work_tab, resolve_element, resolve_work_tab
from lib.browser.access import BrowserAccessDenied, browser_tool_access
from lib.browser.tool_runtime import BrowserToolRuntime

_TAB_GONE_RE = re.compile(r'element discovery failed: Tab \d+ not found')


def _retarget_download_if_tab_gone(note, tab_id, fn_args, runtime):
    if fn_args.get('tabId') is not None:
        return None
    if not note or not _TAB_GONE_RE.search(note):
        return None
    forget_work_tab(runtime.route_key, tab_id)
    retry_tab = resolve_work_tab({}, route_key=runtime.route_key, send=runtime.send)
    if retry_tab is None or retry_tab == tab_id:
        return None
    return retry_tab


@dataclass(frozen=True)
class BrowserDownloadTargetError(RuntimeError):
    """Typed, model-actionable failure while resolving a page link."""

    code: str
    message: str
    retryable: bool
    next_action: str

    def __str__(self) -> str:
        return self.message


def _owned_client(owner_user_id: str, requested_client_id: str) -> str:
    from lib.browser.queue import get_connected_clients

    clients = get_connected_clients(owner_user_id=owner_user_id)
    return str(_rust_bridge.call('download_select_owned_client', {
        'clients': list(clients),
        'requested_client_id': str(requested_client_id or ''),
    }, sanitize=True))


def _link_reader_script(selector: str, *, exact: bool = True) -> str:
    return str(_rust_bridge.call('download_link_reader_script', {
        'selector': str(selector or ''), 'exact': bool(exact),
    }))


def resolve_browser_download_element(
    *,
    owner_user_id: str,
    client_id: str = '',
    tab_id: object = None,
    text: str = '',
    selector: str = '',
) -> tuple[str, str]:
    """Return ``(exact_http_url, resolved_client_id)`` for one page element."""
    validated = _rust_bridge.call('download_validate_target_inputs', {
        'owner_user_id': str(owner_user_id or ''),
        'text': str(text or ''),
        'selector': str(selector or ''),
    })
    owner = str(validated['owner'])
    selected_client = _owned_client(owner, str(client_id or '').strip())
    runtime = BrowserToolRuntime(owner_user_id=owner, client_id=selected_client)
    args = {'tabId': tab_id} if tab_id is not None else {}
    resolved_tab = resolve_work_tab(args, route_key=runtime.route_key, send=runtime.send)
    if resolved_tab is None:
        raise BrowserDownloadTargetError(
            'browser_download_tab_unavailable',
            'No browser tab is available for the download element.',
            True,
            'Open the download page or pass a tab_id from browser_list_tabs.',
        )

    try:
        browser_tool_access(
            'browser_read_page', {'tabId': resolved_tab},
            owner_user_id=owner, client_id=selected_client)
    except BrowserAccessDenied as exc:
        raise BrowserDownloadTargetError(
            'browser_download_access_denied',
            'Browser read access is denied for the download page.',
            False,
            'Grant read access for that site or provide an allowed direct URL.',
        ) from exc

    chosen_selector = str(validated['selector'])
    exact_selector = bool(validated['exact_selector'])
    query = str(validated['query'])
    if not chosen_selector:
        element, note, candidates = resolve_element(
            resolved_tab, query, 'clickable', send=runtime.send)
        if element is None:
            retry_tab = _retarget_download_if_tab_gone(note, resolved_tab, args, runtime)
            if retry_tab is not None and retry_tab != resolved_tab:
                try:
                    browser_tool_access(
                        'browser_read_page', {'tabId': retry_tab},
                        owner_user_id=owner, client_id=selected_client)
                except BrowserAccessDenied as exc:
                    raise BrowserDownloadTargetError(
                        'browser_download_access_denied',
                        'Browser read access is denied for the download page.',
                        False,
                        'Grant read access for that site or provide an allowed direct URL.',
                    ) from exc
                resolved_tab = retry_tab
                element, note, candidates = resolve_element(
                    resolved_tab, query, 'clickable', send=runtime.send)
        if element is None:
            detail = '\n'.join(candidates[:6])
            message = f'Could not resolve download text {query!r}: {note}.'
            if detail:
                message += f' Closest elements:\n{detail}'
            raise BrowserDownloadTargetError(
                'browser_download_target_ambiguous',
                message,
                True,
                'If this target is an action button that opens a dialog or '
                'submits a form, stop using this tool and call browser_click '
                'with the same text instead — buttons expose no download link. '
                'Only retry here (with a more specific text or an exact '
                'selector) when the element is a real <a href> / data-download-url '
                'link to a file.',
            )
        chosen_selector = str(_rust_bridge.call('download_check_resolved_element', {
            'element': element, 'query': query,
        }, sanitize=True))

    result, error = runtime.send(
        'execute_js',
        {'tabId': resolved_tab,
         'code': _link_reader_script(chosen_selector, exact=exact_selector)},
        timeout=10,
    )
    target_url = str(_rust_bridge.call('download_classify_link_reader', {
        'result': result, 'error': error,
    }, sanitize=True))
    return target_url, selected_client


__all__ = ['BrowserDownloadTargetError', 'resolve_browser_download_element']
