# HOT_PATH
"""Browser tool handler and badge dispatch registry."""

from __future__ import annotations

import json
import re

from lib.browser.advanced import ADVANCED_BROWSER_TOOL_NAMES
from lib.log import get_logger
from lib.tasks_pkg.executor import _finalize_tool_round, tool_registry
from lib.tasks_pkg.manager import append_event
from lib.tools.browser import BROWSER_TOOL_NAMES, PAGE_PREVIEW_TOOL_NAMES
from lib.tools.image_gen import IMAGE_GEN_TOOL_NAMES
from lib.tools.result_envelope import tool_result_error

from lib.tools.result_envelope import ToolResultEnvelopeV2

logger = get_logger(__name__)

# One bounded reconnect window before enqueue, shared by roots and children.
# It covers the bridge's ordinary long poll plus a transport retry; it never
# retries an already-issued page action.
BROWSER_CONNECTION_WAIT_SECONDS = 15.0

# Browser owners whose results are projected here before events and capture.
# Preview is an independent owner and screenshot data remains untouched.
_BROWSER_OUTPUT_PROJECTION_TOOLS = frozenset({
    'browser_list_tabs', 'browser_read_page', 'browser_research_page',
    'browser_devtools', 'browser_navigate',
    'browser_close_tab', 'browser_execute_js', 'browser_get_cookies',
    'browser_get_history', 'browser_click', 'browser_type',
    'browser_press_key', 'browser_scroll', 'browser_check',
    'browser_select_option', 'browser_menu_click', 'browser_fill_form',
})


# ── Browser tool badge registry ─────────────────────────────────────────

def _badge_list_tabs(meta, fn_name, display_text, chars, is_screenshot):
    if tool_result_error(display_text) is not None:
        meta['badge'] = 'error'
        return
    m = re.search(r'\((\d+) total\)', display_text[:200])
    meta['badge'] = f'{m.group(1)} tabs' if m else 'tabs'
    meta['snippet'] = display_text[:150].replace('\n', ' ')

def _badge_read_tab(meta, fn_name, display_text, chars, is_screenshot):
    meta['badge'] = (
        'error' if tool_result_error(display_text) is not None
        else f'{chars:,} chars')

def _badge_ok_or_error(label_ok, label_fail='error'):
    """Factory for simple ok/fail badge handlers.

    Badges are plain text (no emoji) per CLAUDE.md §3.4 — the frontend
    renders the per-tool SVG icon and colors the badge by ok/fail class.
    """
    def _handler(meta, fn_name, display_text, chars, is_screenshot):
        if tool_result_error(display_text) is not None:
            meta['badge'] = label_fail
            return
        # Failure envelopes seen across the browser handlers:
        #   'Error …'                       (bridge/validation errors)
        #   '<fn_name> failed: …'           (advanced tools, dispatch.py)
        #   '<fn_name> error: …'            (advanced tools, dispatch.py)
        #   'Click failed: …' / 'No clear match …' / 'Timeout: …' (v2 actions)
        # Success envelopes ('Clicked …', 'Typed …', '… succeeded (N steps)',
        # arbitrary execute_js JSON) never START with those words, so the
        # anchor on the head keeps arbitrary result text from false-failing.
        head = display_text[:80]
        ok = not re.match(
            r'(?i)\s*(error\b|no clear match\b|timeout\b|[\w .]*\bfailed\b|[\w .]*\berror\b)',
            head)
        meta['badge'] = label_ok if ok else label_fail
    return _handler

def _badge_screenshot(meta, fn_name, display_text, chars, is_screenshot):
    meta['badge'] = 'captured' if is_screenshot else 'failed'

def _badge_devtools(meta, fn_name, display_text, chars, is_screenshot):
    if (tool_result_error(display_text) is not None
            or re.match(r'(?i)\s*error\b', display_text[:80])):
        meta['badge'] = 'error'
        return
    match = re.match(r'DevTools ([a-z_]+)', display_text[:100])
    meta['badge'] = match.group(1).replace('_', ' ') if match else 'devtools'

def _badge_regex_count(pattern, unit, fallback='done'):
    """Factory for badges that extract a count via regex."""
    def _handler(meta, fn_name, display_text, chars, is_screenshot):
        if tool_result_error(display_text) is not None:
            meta['badge'] = 'error'
            return
        m = re.search(pattern, display_text[:200])
        meta['badge'] = f'{m.group(1)} {unit}'.strip() if m else fallback
    return _handler

_BROWSER_BADGE_DISPATCH = {

    'browser_site':                     _badge_ok_or_error('site', 'error'),
    'browser_list_tabs':                _badge_list_tabs,
    'browser_read_page':                _badge_read_tab,
    'browser_research_page':            _badge_read_tab,
    'browser_devtools':                 _badge_devtools,
    'browser_execute_js':               _badge_ok_or_error('ok', 'error'),
    'browser_screenshot':               _badge_screenshot,
    'browser_click':                    _badge_ok_or_error('clicked', 'failed'),
    'browser_scroll':                   _badge_ok_or_error('scrolled', 'error'),
    'browser_type':                     _badge_ok_or_error('typed', 'failed'),
    'browser_press_key':                _badge_ok_or_error('sent', 'failed'),
    'browser_check':                    _badge_ok_or_error('set', 'failed'),
    'browser_select_option':            _badge_ok_or_error('selected', 'failed'),
    'browser_menu_click':               _badge_ok_or_error('clicked', 'failed'),
    'browser_fill_form':                _badge_ok_or_error('filled', 'failed'),
    'browser_get_cookies':              _badge_regex_count(r'(\d+) cookies?', 'cookies'),
    'browser_get_history':              _badge_regex_count(r'(\d+) results?', 'results'),
    'browser_close_tab':                _badge_ok_or_error('closed', 'failed'),
    'browser_navigate':                 _badge_ok_or_error('done', 'failed'),
    'browser_preview_page':             _badge_screenshot,
}


def _unfiltered_browser_result(content, text, reason):
    """Retain the accepted evidence while making a skipped filter explicit."""
    from lib.tools.result_value import TrustedResultText
    shown = f'{text}\n\nContent filter skipped: {reason}; result is not relevance-filtered.'
    if isinstance(content, TrustedResultText):
        return TrustedResultText(shown, canonical=content.canonical, envelope=content.envelope), shown
    return shown, shown


def _filter_browser_read(task, content, text, metadata, presentation):
    """Filter only under the verified original source identity, never a display URL."""
    from lib.browser.access import is_read_allowed
    from lib.search.url_access import blocked_url_message
    from lib.tasks_pkg.manager import task_user_id
    from lib.tools.result_envelope import typed_tool_error
    from lib.tools.result_value import posthook_result

    original_url = (metadata or {}).get('_filterOriginalUrl')
    if not isinstance(original_url, str) or not original_url:
        return _unfiltered_browser_result(content, text, 'source URL was not verified')
    try:
        owner = task_user_id(task)
        allowed = (is_read_allowed(str(owner), original_url)
                   and not blocked_url_message(original_url, owner_user_id=owner))
    except Exception:
        allowed = False
    if not allowed:
        denied = typed_tool_error(
            'browser_access_denied', retryable=False,
            message='Browser read was denied by the current domain policy.',
            next_action='Use an allowed source or update the access policy.',
        ).to_envelope_text()
        return denied, str(denied)
    if presentation.url(original_url) != original_url:
        return _unfiltered_browser_result(content, text, 'source URL contains sensitive data')
    content = posthook_result(content, presentation.content)
    text = str(content)
    try:
        from lib.search.search_runtime import ensure_search_runtime
        ensure_search_runtime()
        from tofu_search.fetch.content_filter import IRRELEVANT_SENTINEL, filter_web_content
        filtered = filter_web_content(
            text, url=original_url, query='', user_question=task.get('lastUserQuery', ''))
        if filtered == IRRELEVANT_SENTINEL:
            logger.info('[Browser:read_tab] LLM deemed page irrelevant')
        elif filtered and filtered != text:
            logger.info('[Browser:read_tab] LLM-filtered %d → %d chars', len(text), len(filtered))
            return filtered, filtered
    except Exception as exc:
        logger.warning('[Browser:read_tab] Content filter failed (%s)', type(exc).__name__)
        return _unfiltered_browser_result(content, text, 'filter was unavailable')
    return content, text


@tool_registry.tool_set(BROWSER_TOOL_NAMES | ADVANCED_BROWSER_TOOL_NAMES | PAGE_PREVIEW_TOOL_NAMES, category='browser',
                        description='Execute a browser automation tool')
def _handle_browser_tool(task, tc, fn_name, tc_id, fn_args, rn, round_entry, cfg, project_path, project_enabled, all_tools=None):
    if fn_name not in _BROWSER_OUTPUT_PROJECTION_TOOLS:
        return _handle_browser_tool_scoped(task, tc, fn_name, tc_id, fn_args, rn, round_entry,
                                           cfg, project_path, project_enabled, all_tools)
    # Bounded browser calls can run on a fresh worker context. Re-enter the
    # existing task-bound owner/tenant credential authority on that worker;
    # never derive a scope from model args, browser tabs or a default tenant.
    from contextlib import ExitStack
    from lib.browser.presentation import task_browser_presentation_scope
    from lib.tools.result_envelope import typed_tool_error

    stack = ExitStack()
    try:
        presentation = stack.enter_context(task_browser_presentation_scope(task))
    except Exception:
        stack.close()
        withheld = typed_tool_error(
            'browser_presentation_unavailable', retryable=True,
            message='Browser result withheld because display protection is unavailable.',
            next_action='Retry after the credential display authority is available.',
        ).to_envelope_text()
        _finalize_tool_round(task, rn, round_entry,
            [{'type': 'error', 'content': withheld, 'toolName': fn_name}], status='error')
        return tc_id, withheld, False
    with stack:
        return _handle_browser_tool_scoped(task, tc, fn_name, tc_id, fn_args, rn, round_entry,
                                           cfg, project_path, project_enabled, all_tools,
                                           presentation=presentation)


def _handle_browser_tool_scoped(task, tc, fn_name, tc_id, fn_args, rn, round_entry, cfg,
                                project_path, project_enabled, all_tools=None, *, presentation=None):
    from lib.browser.dispatch import execute_browser_tool
    browser_client_id = cfg.get('browserClientId') or None

    display_metadata = {} if fn_name in ('browser_execute_js', 'browser_read_page') else None
    if fn_name in PAGE_PREVIEW_TOOL_NAMES or fn_name == 'browser_fill_form':
        # browser_preview_page renders server-side and resolves project-
        # relative HTML paths; browser_fill_form's type='file' fields resolve
        # project-relative upload paths through the same workspace seam.
        # Handlers on the BROWSER_HANDLERS table receive fn_args only, so the
        # workspace root travels as an internal (underscore-prefixed) arg.
        fn_args = dict(fn_args or {})
        fn_args['_projectPath'] = project_path
    tool_content = execute_browser_tool(
        fn_name, fn_args, client_id=browser_client_id,
        owner_user_id=str(task.get('_userId') or ''),
        work_key=str(cfg.get('browserWorkKey') or ''),
        connection_wait=BROWSER_CONNECTION_WAIT_SECONDS,
        cancellation=task.get('abort_event'),
        **({'display_metadata': display_metadata} if display_metadata is not None else {}))
    typed_error = tool_result_error(tool_content)

    is_screenshot = isinstance(tool_content, dict) and tool_content.get('__screenshot__')
    abort_event = task.get('abort_event')
    if (fn_name in PAGE_PREVIEW_TOOL_NAMES and is_screenshot
            and typed_error is None and (task.get('aborted') or (
                abort_event is not None and abort_event.is_set()))):
        from lib.turn_verdict import stopped_tool_result
        stopped = stopped_tool_result(task.get('_abort_reason'))
        _finalize_tool_round(
            task, rn, round_entry,
            [{'type': 'error', 'content': stopped, 'toolName': fn_name}],
            status='aborted')
        return tc_id, stopped, False
    if is_screenshot:
        display_text = (f'Page preview rendered ({tool_content.get("format", "jpeg")})'
                        if fn_name in PAGE_PREVIEW_TOOL_NAMES
                        else f'Screenshot captured ({tool_content.get("format", "png")})')
    elif isinstance(tool_content, ToolResultEnvelopeV2):
        display_text = tool_content.to_model_text()
    else:
        display_text = tool_content if isinstance(tool_content, str) else json.dumps(tool_content, ensure_ascii=False)

    # Text-bearing read_page modes receive the LLM content filter. Structured
    # elements/app_state responses must remain machine-readable.
    is_read_tab = (fn_name == 'browser_read_page'
                   and (fn_args or {}).get('mode', 'auto') in ('auto', 'text')
                   and isinstance(tool_content, str)
                   and typed_error is None
                   and not tool_content.startswith('Error'))
    if is_read_tab and not display_text.startswith('Browser content:') and len(display_text) > 1500:
        tool_content, display_text = _filter_browser_read(
            task, tool_content, display_text, display_metadata, presentation)
        typed_error = tool_result_error(tool_content)

    # Project complete browser output before clipping or publishing the early
    # result event.  The shared hook also transforms an independent canonical
    # source, even when its visible projection contained no known credential.
    if presentation is not None and not is_screenshot:
        from lib.tools.result_value import posthook_result
        tool_content = posthook_result(tool_content, presentation.content)
        typed_error = tool_result_error(tool_content)
        display_text = (tool_content.to_model_text()
                        if isinstance(tool_content, ToolResultEnvelopeV2)
                        else tool_content if isinstance(tool_content, str)
                        else json.dumps(tool_content, ensure_ascii=False))

    chars = len(display_text)
    meta = {
        'title': fn_name, 'source': 'Browser', 'fetched': True,
        'fetchedChars': chars, 'url': '',
        'snippet': display_text[:120].replace('\n', ' '),
        'badge': f'{chars} chars',
    }
    if display_metadata and display_metadata.get('tabTitle'):
        title = display_metadata['tabTitle']
        meta['tabTitle'] = presentation.text(title) if presentation else title
    if is_read_tab and display_metadata and display_metadata.get('url'):
        original_url = display_metadata['url']
        shown_url = presentation.url(original_url) if presentation else original_url
        # Sources are navigable links, not redacted pseudo-URLs.
        meta['url'] = original_url if shown_url == original_url else ''
    # ── Screenshot: render the captured image inline in the timeline ──
    # The extension returns a full ``data:<mime>;base64,...`` URL; expose it
    # via ``imageDataUris`` (the same field read_files/inspect_image use) so
    # the frontend draws an <img> instead of a useless "N chars" row.
    if is_screenshot and tool_content.get('dataUrl'):
        fmt = tool_content.get('format', 'png')
        meta['imageDataUris'] = [{
            'uri': tool_content['dataUrl'],
            'format': fmt,
            'filename': f'screenshot.{fmt}',
        }]
    badge_fn = _BROWSER_BADGE_DISPATCH.get(fn_name)
    if badge_fn is not None:
        badge_fn(meta, fn_name, display_text, chars, is_screenshot)
    _finalize_tool_round(
        task, rn, round_entry, [meta],
        status='error' if typed_error is not None else 'done')
    # Evidence is a read that delivered an accepted page, the URL this row
    # names in the Sources footer; blocked, empty or sparse reads are not.
    return tc_id, tool_content, bool(meta['url'])


# ═══ Image generation handler (extracted to executor_image.py) ═══════

from lib.tasks_pkg.executor_image import register_image_gen_handler as _reg_image

_reg_image(tool_registry, IMAGE_GEN_TOOL_NAMES, _finalize_tool_round, append_event)
del _reg_image
