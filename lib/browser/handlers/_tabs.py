"""Current tab lifecycle and navigation handlers.

Handlers for listing, reading, creating, closing tabs and navigating.
Each handler receives an explicit :class:`BrowserToolRuntime` authority.
"""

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
        # Unknown rows cannot prove domain authority and must not be echoed or
        # misrepresented as an empty tab list.
        if any(not isinstance(t, dict) or not isinstance(t.get('id'), int)
               or isinstance(t.get('id'), bool)
               or not isinstance(t.get('url'), str)
               or not isinstance(t.get('title', ''), str) for t in result):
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
            # Empty URLs and unprovable rows are withheld independently; one
            # pending tab must not hide every other valid tab.
            allowed = bool(t['url']) and page_display_allowed(
                runtime.owner_user_id, t['url'])
            if allowed is None:
                policy_errors += 1
            if allowed:
                visible.append(t)
            else:
                withheld += 1
        if policy_errors and not visible:
            return typed_tool_error(
                'browser_tab_policy_unavailable', retryable=True,
                message='Tab access policy could not be verified; details withheld.',
                next_action='Retry after the browser access policy is available.',
            ).to_envelope_text()
        if not result:
            header = 'Open tabs (0 total):\n'
        elif withheld:
            header = f'Open tabs ({len(visible)} shown, {withheld} withheld):\n'
        else:
            header = f'Open tabs ({len(visible)} total):\n'
        lines = [header]
        for t in visible:
            active_mark = ' * (active)' if t.get('active') else ''
            automation_mark = (' [automation tab — implicit actions land here]'
                               if t.get('automation') else '')
            client_mark = (' [Tofu client — never navigated]'
                           if t.get('isClient') else '')
            # Authorization and work-tab selection above use the original;
            # the displayed URL is never a navigation credential.
            raw_url = t['url']
            url = presentation.url(raw_url)
            title = presentation.text(t.get('title', '(no title)'))
            lines.append(
                f'  Tab {t["id"]}: {title}{active_mark}{automation_mark}{client_mark}')
            lines.append(f'    URL: {url}')
        # Seed only from the already-filtered result. Re-querying through the
        # resolver would both waste a bridge round and could remember a tab
        # whose domain was removed by the owner-scoped read policy above.
        # Only automation tabs are eligible: the tab the owner is looking at
        # (the Tofu chat, their reading, their form) must never become the
        # implicit action target of a later tab_id-less call. Those tabs stay
        # addressable by passing their id explicitly.
        from lib.browser._resolve import remember_work_tab
        selected = next((t for t in visible
                         if t.get('automation') and not t.get('isClient')
                         and t.get('id') is not None), None)
        if selected is not None:
            remember_work_tab(runtime.route_key, selected['id'])
        return '\n'.join(lines)
    return _invalid_tab_list()


def _render_read_result(result, tab_id, *, network_text='', max_chars=50_000,
                        owner_user_id=None):
    """Format only errors/elements; page content belongs to collect_content.

    The legacy keyword signature remains for callers, but network_text is
    deliberately ignored: this formatter has no owner-scoped acceptance context.
    Callers must authorize the result URL before displaying element metadata.
    """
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
                   else redact_url(result.get('url')))
            url = url[:budget]
            output = (f'Tab: {title}\nURL: {url}\n'
                      f'Found {len(elements)} element(s):\n')[:budget]
            for i, element in enumerate(elements[:budget]):
                if len(output) >= budget:
                    break
                if not isinstance(element, dict):
                    continue
                text = bounded_string(element.get('text'), 2000).strip()
                if text:
                    tag = bounded_string(element.get('tag'), 80) or '?'
                    output += f'\n[{i+1}] <{tag}> {text}'[:budget - len(output)]
            return output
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
