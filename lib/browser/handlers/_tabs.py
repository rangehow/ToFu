"""Current tab lifecycle and navigation handlers.

Handlers for listing, reading, creating, closing tabs and navigating.
Each handler receives an explicit :class:`BrowserToolRuntime` authority.
"""

from lib.browser import _rust_bridge
from lib.browser.network_evidence import redact_url
from lib.log import get_logger
from lib.tools.result_envelope import typed_tool_error

logger = get_logger(__name__)


def _result_url_allowed(result, runtime) -> bool:
    """Fail closed when a read completed after a cross-domain redirect."""
    if not isinstance(result, dict) or not result.get('url'):
        return False
    try:
        from lib.browser.access import is_read_allowed
        return is_read_allowed(
            runtime.owner_user_id, result.get('url') or '')
    except Exception as exc:
        logger.debug('read result URL policy check failed closed: %s', exc)
        return False


def _invalid_tab_list():
    return typed_tool_error(
        'browser_list_tabs_invalid_result', retryable=True,
        message='The browser returned an invalid tab list; details were withheld.',
        next_action='Reconnect the selected browser and retry the tab listing.',
    ).to_envelope_text()


def _handle_list_tabs(fn_args, runtime):
    result, error = runtime.send('list_tabs', timeout=15)
    if error:
        return typed_tool_error(
            'browser_list_tabs_failed', retryable=True,
            message='Error listing tabs: browser transport failed; details withheld.',
            next_action=(
                'Report the failed browser read. Check the selected extension '
                'connection and bridge diagnostics, then retry after recovery. '
                'Do not infer that there are no tabs from this failed read.'),
        ).to_envelope_text()
    if isinstance(result, list):
        if not _rust_bridge.call('handlers_validate_tab_list_shape', {'result': result}, sanitize=True):
            return _invalid_tab_list()
        from lib.browser.presentation import BrowserPresentation, page_display_allowed
        presentation = BrowserPresentation(runtime.owner_user_id)
        if not presentation.available:
            return typed_tool_error(
                'browser_presentation_unavailable', retryable=True,
                message='Tab details withheld because display protection is unavailable.',
                next_action='Retry after the credential display authority is available.',
            ).to_envelope_text()
        visible, withheld, policy_errors = [], 0, 0
        for t in result:
            allowed = bool(t['url']) and page_display_allowed(runtime.owner_user_id, t['url'])
            if allowed is None:
                policy_errors += 1
            if allowed:
                visible.append({
                    'id': t['id'],
                    'active': bool(t.get('active')),
                    'automation': bool(t.get('automation')),
                    'isClient': bool(t.get('isClient')),
                    'title': presentation.text(t.get('title', '(no title)')),
                    'url': presentation.url(t['url']),
                })
            else:
                withheld += 1
        if policy_errors and not visible:
            return typed_tool_error(
                'browser_tab_policy_unavailable', retryable=True,
                message='Tab access policy could not be verified; details withheld.',
                next_action='Retry after the browser access policy is available.',
            ).to_envelope_text()
        formatted = _rust_bridge.call('handlers_format_tab_list', {
            'visible': visible, 'total_raw': len(result), 'withheld': withheld,
        })
        if formatted.get('selected_work_tab') is not None:
            from lib.browser._resolve import remember_work_tab
            remember_work_tab(runtime.route_key, formatted['selected_work_tab'])
        return str(formatted['text'])
    return _invalid_tab_list()


def _render_read_result(result, tab_id, *, network_text='', max_chars=50_000,
                        owner_user_id=None):
    """Format only errors/elements; page content belongs to collect_content."""
    try:
        budget = max(0, min(int(max_chars), 50_000))
    except (TypeError, ValueError, OverflowError):
        budget = 50_000

    presentation = None
    if owner_user_id is not None:
        from lib.browser.presentation import BrowserPresentation
        presentation = BrowserPresentation(owner_user_id)

    def bounded_string(value, limit=budget):
        if not isinstance(value, str):
            return ''
        return (presentation.text(value) if presentation else value)[:limit]

    if isinstance(result, dict):
        if result.get('error'):
            error = bounded_string(result['error']) or 'Browser read failed'
            return f'Error: {error}'[:budget]
        elements = result.get('elements')
        if isinstance(elements, list):
            title = bounded_string(result.get('title'))
            url = (presentation.url(result.get('url')) if presentation
                   else redact_url(result.get('url')))[:budget]
            projected_els = []
            for el in elements[:budget]:
                if isinstance(el, dict):
                    projected_els.append({
                        'tag': bounded_string(el.get('tag'), 80) or '?',
                        'text': bounded_string(el.get('text'), 2000),
                    })
                else:
                    projected_els.append(None)
            return str(_rust_bridge.call('handlers_format_render_read_elements', {
                'title': title, 'url': url, 'elements': projected_els,
                'budget': budget, 'total_count': len(elements),
            }, sanitize=True))
    return 'Error: browser page content requires unified content collection'[:budget]


def _handle_close_tab(fn_args, runtime):
    params = {}
    if fn_args.get('tabId') is not None:
        params['tabId'] = int(fn_args['tabId'])
    if fn_args.get('tabIds'):
        params['tabIds'] = [int(t) for t in fn_args['tabIds']]
    result, error = runtime.send('close_tab', params, timeout=10)
    if error:
        return f'Error closing tab(s): {error}'
    if isinstance(result, dict) and result.get('closed'):
        from lib.browser._resolve import forget_work_tab
        closed = result['closed']
        for cid in (closed if isinstance(closed, list) else [closed]):
            forget_work_tab(runtime.route_key, cid)
        return f'Closed tab(s): {closed}'
    return typed_tool_error(
        'browser_close_tab_invalid_result', retryable=True,
        message='The browser returned an invalid close result; details were withheld.',
        next_action='Check the browser connection and tab state before retrying.',
    ).to_envelope_text()


def _invalid_navigation_result():
    return typed_tool_error(
        'browser_navigation_invalid_result', retryable=True,
        message='The browser returned an invalid navigation result; details were withheld.',
        next_action='Check the browser connection and tab state before retrying.',
    ).to_envelope_text()


def _handle_navigate(fn_args, runtime):
    # New-tab and same-tab navigation share one model-facing contract. Load
    # waiting is on by default so the next action cannot race navigation.
    from lib.browser._resolve import remember_work_tab, resolve_work_tab
    url = fn_args.get('url')
    if not url:
        return 'Error: url is required.'
    from lib.search.url_access import blocked_url_message
    owner = getattr(runtime, 'owner_user_id', None)
    from lib.browser.presentation import BrowserPresentation, page_display_allowed
    presentation = BrowserPresentation(owner)

    def display_destination(value):
        raw = value if isinstance(value, str) else ''
        if not raw or not page_display_allowed(owner, raw):
            return '[destination withheld by policy]'
        return presentation.url(raw)

    refusal = blocked_url_message(url, owner_user_id=int(owner) if owner else None)
    if refusal:
        return refusal
    tab_id = None
    if not fn_args.get('newTab'):
        tab_id = resolve_work_tab(
            fn_args, route_key=runtime.route_key, send=runtime.send)
    # No automation tab to continue in (first use, expired memory, or the
    # last one was closed): open one in the BACKGROUND. Repurposing a tab the
    # owner is using — and stealing their focus — is never the answer, so
    # same-tab navigation degrades to a fresh hidden tab instead of seeding a
    # user tab.
    if fn_args.get('newTab') or tab_id is None:
        params = {
            'url': url,
            'active': fn_args.get('active', False),
            'waitForLoad': fn_args.get('waitForLoad', True),
            'timeoutMs': 20_000,
        }
        result, error = runtime.send('create_tab', params, timeout=35)
        if error:
            return f'Error opening new tab: {error}'
        if isinstance(result, dict):
            new_id = result.get('id')
            remember_work_tab(runtime.route_key, new_id)
            return (f'Opened new tab #{new_id} -> {display_destination(url)} '
                    f'(now the working tab)')
        return _invalid_navigation_result()
    params = {
        'tabId': int(tab_id),
        'url': url,
        'waitForLoad': fn_args.get('waitForLoad', True),
    }
    result, error = runtime.send('navigate', params, timeout=35)
    if error:
        return f'Error navigating tab {tab_id}: {error}'
    if isinstance(result, dict):
        # The extension refuses to navigate the Tofu client tab and opens a
        # new tab instead — follow it so the next tab_id-less call lands on
        # the new page, not back on the chat.
        remember_work_tab(runtime.route_key, result.get('id', tab_id))
        if result.get('redirectedToNewTab'):
            return (f'Tab #{tab_id} is the Tofu client tab and is never '
                    f'navigated; opened new tab #{result.get("id")} -> '
                    f'{display_destination(result.get("url", url))} instead (now the working tab)')
        return f'Navigated tab #{result.get("id", tab_id)} -> {display_destination(result.get("url", url))} (status: {result.get("status", "?")})'
    return _invalid_navigation_result()
