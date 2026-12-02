"""Unified page-reading handler and its internal representations.

Handlers for summarizing a page and extracting app/framework state.
Every bridge call uses an explicit request-scoped runtime.
"""

import json

from lib.browser import _rust_bridge
from lib.log import get_logger

logger = get_logger(__name__)


def _summarize_page(fn_args, runtime):
    tab_id = fn_args.get('tabId')
    if tab_id is None:
        return 'Error: tabId is required.'
    result, error = runtime.send(
        'summarize_page', {'tabId': int(tab_id)}, timeout=15)
    if error:
        return f'Error summarizing page: {error}'
    from ._tabs import _result_url_allowed
    if not _result_url_allowed(result, runtime):
        return 'Error: browser summary result was denied by domain policy'
    if isinstance(result, dict):
        from lib.browser.presentation import BrowserPresentation
        presentation = BrowserPresentation(runtime.owner_user_id)
        projected = {
            'title': presentation.text(result.get('title', 'Untitled')),
            'url': presentation.url(result.get('url', '')),
            'framework': result.get('framework', 'Unknown'),
            'canvasCount': result.get('canvasCount', 0),
            'svgCount': result.get('svgCount', 0),
            'domElementCount': result.get('domElementCount', 0),
            'mainButtons': [
                {'text': presentation.text(str(b.get('text', '(no text)'))),
                 'selector': presentation.text(str(b.get('selector', '')))[:512]}
                for b in (result.get('mainButtons') or [])[:10]
            ],
            'mainLinks': [
                {'text': presentation.text(str(lnk.get('text', '(no text)'))),
                 'href': presentation.url(lnk.get('href', ''))}
                for lnk in (result.get('mainLinks') or [])[:10]
            ],
            'forms': [
                {'method': frm.get('method', 'GET'),
                 'action': presentation.url(frm.get('action', '')),
                 'inputCount': frm.get('inputCount', 0)}
                for frm in (result.get('forms') or [])
            ],
            'tables': result.get('tables') or [],
            'hasModal': bool(result.get('hasModal')),
        }
        return str(_rust_bridge.call(
            'handlers_format_page_summary', {'projected': projected}, sanitize=True,
        ))
    return json.dumps(result, ensure_ascii=False, indent=2)


def _handle_read_page(fn_args, runtime):
    """browser_read_page — the ONE perception entry (v2, ).

    Merges read_tab / summarize_page / get_interactive_elements /
    get_app_state; mode='media' runs the fixed inventory projection owned by
    ``lib.browser.media``. mode='auto' reads the text optimistically, consults
    the page's embedded data islands (``lib.browser.data_islands``) only when
    the rendered page supplied nothing, and only then pays for a structural
    summary — the canvas/SPA routing the old descriptions taught the model to
    do by hand. mode='data' reads captured API data and the islands.
    """
    from lib.browser._resolve import resolve_work_tab
    from ._interact import _read_elements
    from ._tabs import (
        _render_read_result,
        _result_url_allowed,
    )

    from lib.browser.content_contract import ReadTarget
    try:
        target = ReadTarget.from_value(fn_args.get('target'))
    except ValueError as exc:
        return f'Error: {exc}'
    tab_id = resolve_work_tab(
        fn_args, route_key=runtime.route_key, send=runtime.send)
    if tab_id is None:
        return ('Error: no tab to read. Pass tab_id, or call '
                'browser_list_tabs / browser_navigate first.')
    mode = str(fn_args.get('mode') or 'auto').lower()
    if mode == 'data':
        from lib.browser.protocol import (
            BrowserCapability, BrowserUpgradeRequired, require_capabilities,
        )
        api_note = ''
        try:
            require_capabilities(
                runtime.client_id, [BrowserCapability.NETWORK_BODY])
        except BrowserUpgradeRequired as exc:
            # Islands need no capture capability; the read continues without
            # captured bodies and says so.
            api_note = ('Captured API data unavailable: browser extension upgrade '
                        'required for captured API data; missing capabilities: '
                        f'{", ".join(exc.missing)}.')
        result, error = runtime.send('read_tab', {
            'tabId': int(tab_id), 'maxChars': 80_000,
        }, timeout=30)
        if error:
            return f'Error reading page data from tab {tab_id}: {error}'
        if not _result_url_allowed(result, runtime):
            return 'Error: browser read result was denied by domain policy'
        if api_note:
            result = {key: value for key, value in result.items()
                      if key not in ('network', 'networkResponses')}
        from lib.browser.content import collect_content, render_content
        from lib.browser.data_islands import render_islands_report, with_islands
        islands = _read_islands(tab_id, result, runtime)
        content = collect_content(with_islands(result, islands),
                                  owner_user_id=runtime.owner_user_id,
                                  target=target, representation='data')
        return '\n\n'.join(part for part in (
            render_content(content), api_note,
            render_islands_report(islands, content, target=target)) if part)
    if mode == 'elements':
        return _read_elements({
            'tabId': tab_id,
            'viewport': fn_args.get('viewport', False),
            'maxElements': fn_args.get('maxElements', 200),
        }, runtime)
    if mode == 'app_state':
        return _read_app_state(
            {'tabId': tab_id, 'depth': fn_args.get('depth')}, runtime)
    if mode == 'media':
        from lib.browser.media import (
            accept_media_inventory,
            media_inventory_script,
            render_media_inventory,
        )
        result, error = runtime.send('execute_js', {
            'tabId': int(tab_id), 'code': media_inventory_script(),
        })
        if error:
            return f'Error reading media from tab {tab_id}: {error}'
        if isinstance(result, dict) and result.get('__error'):
            return (f'Error reading media from tab {tab_id}: the inventory '
                    'script failed on this page.')
        if not _result_url_allowed(result, runtime):
            return 'Error: browser read result was denied by domain policy'
        return render_media_inventory(
            accept_media_inventory(result, owner_user_id=runtime.owner_user_id),
            tab_id=tab_id)
    if mode not in ('auto', 'text'):
        return (f"Error: unknown mode '{mode}' — use auto (default), text, "
                f"data, elements, app_state, or media.")
    # ── auto: optimistic text read; diagnose only when nothing was accepted ──
    result, error = runtime.send('read_tab', {
        'tabId': int(tab_id), 'selector': fn_args.get('selector'),
        'maxChars': 80_000,
    }, timeout=30)
    if error:
        return f'Error reading tab {tab_id}: {error}'
    if not _result_url_allowed(result, runtime):
        return 'Error: browser read result was denied by domain policy'
    if isinstance(result, dict) and not result.get('error') and not result.get('elements'):
        from lib.browser.content import collect_content, render_content
        if mode == 'text':
            # Explicit DOM mode uses the same acceptance core, without API/state enrichment.
            result = {key: value for key, value in result.items()
                      if key not in ('network', 'networkResponses', 'initialStatePayloads')}
        content = collect_content(result, owner_user_id=runtime.owner_user_id,
                                  target=target)
        islands = None
        if (mode == 'auto' and content['status'] == 'unavailable'
                and not content['coverage']['stop_reason'].startswith('http_error_')):
            # Structural trigger: embedded data is consulted only when the
            # rendered page supplied nothing, so it never replaces DOM content.
            from lib.browser.data_islands import with_islands
            islands = _read_islands(tab_id, result, runtime)
            if islands.payloads:
                enriched = collect_content(
                    with_islands(result, islands),
                    owner_user_id=runtime.owner_user_id, target=target)
                if enriched['status'] != 'unavailable':
                    content = enriched
        # Acceptance, HTTP classification and policy used the original page.
        # Only now protect the complete page title before reproducing the
        # receipt's 512-character display bound.
        _project_accepted_page_title(content, result.get('title'), runtime)
        if (content['status'] in ('ok', 'partial', 'empty', 'blocked')
                or content['coverage']['stop_reason'].startswith('http_error_')):
            # The accepted page URL names this read on its timeline row,
            # which the answer's Sources footer cites as an opened page.
            if content['status'] in ('ok', 'partial') and runtime.display_metadata is not None:
                runtime.display_metadata['url'] = content['url']
            return _render_with_evidence(content)
        body = render_content(content)
        islands_report = ''
        if islands is not None and islands.available and islands.found:
            from lib.browser.data_islands import render_islands_report
            islands_report = '\n\n' + render_islands_report(
                islands, content, target=target)
        # The same acceptance owner, untargeted, measures the page's own
        # readable text, so a target that selected nothing is never
        # misdiagnosed as a Canvas/SPA page.
        page_text = ''
        if target != ReadTarget():
            page_text = collect_content(
                result, owner_user_id=runtime.owner_user_id)['content']
        # The receipt leads, so the task layer's page-text filter never
        # rewrites this diagnosis.
        if page_text:
            if target.query:
                return (
                    body + '\n\nNo content matched the requested target query '
                    f'{json.dumps(target.query, ensure_ascii=False)}: the page '
                    f'has {len(page_text)} chars of accepted text, but the query '
                    'does not occur verbatim (case-insensitive) in that text or '
                    'in any record.\n'
                    'Next step: retry browser_read_page without target.query, '
                    'or with a shorter or different keyword.' + islands_report)
            return (
                body + '\n\nNo content matched the requested target kind '
                f'"{target.kind}": the page has {len(page_text)} chars of '
                'accepted text, but none of it is content of that kind.\n'
                'Next step: retry browser_read_page with target.kind="auto", '
                'or without target.' + islands_report)
        # Sparse: the page is likely Canvas/SVG/SPA — attach the structural
        # summary (framework, forms, canvas count) so the model gets the
        # diagnosis instead of having to make it.
        summary = _summarize_page({'tabId': tab_id}, runtime)
        from lib.browser.presentation import BrowserPresentation
        original_url = result.get('url', '')
        shown_url = BrowserPresentation(runtime.owner_user_id).url(original_url)
        research_hint = (f'browser_research_page(url={json.dumps(original_url, ensure_ascii=False)})'
                         if shown_url == original_url else
                         'browser_research_page with an authorized original URL')
        diagnostic = (
            f'Text extraction is sparse ({len(page_text)} chars of page text '
            f'accepted) — the page is likely Canvas/SVG/SPA-rendered.\n'
            f'Next steps: {research_hint} '
            f'for automatic network/state/scroll extraction, browser_screenshot '
            f'to SEE the layout, or mode="app_state" for framework/chart data.\n\n'
            f'--- Structural summary ---\n{summary}\n\n'
            f'--- Extracted text (sparse) ---\n{body}'
        )
        return diagnostic + islands_report
    # Keep the verified original only as an internal filter/cache identity;
    # display metadata publishes neither this private key nor its raw value.
    if (isinstance(result, dict) and isinstance(result.get('elements'), list)
            and runtime.display_metadata is not None):
        runtime.display_metadata['_filterOriginalUrl'] = result.get('url')
    return _render_read_result(result, tab_id, owner_user_id=runtime.owner_user_id)


def _read_islands(tab_id, page, runtime):
    """Run the fixed island reader on the tab just read; a failure only
    loses the islands, never the rest of the read."""
    from lib.browser.data_islands import IslandRead, data_islands_script, parse_islands
    from ._tabs import _result_url_allowed

    page_url = str(page.get('finalUrl') or page.get('url') or '')
    result, error = runtime.send('execute_js', {
        'tabId': int(tab_id), 'code': data_islands_script(),
    })
    if error:
        return IslandRead.unavailable(page_url, f'reader command failed: {str(error)[:200]}')
    if not isinstance(result, dict) or result.get('__error') or not result.get('url'):
        return IslandRead.unavailable(page_url, 'the reader script returned no page result')
    if not _result_url_allowed(result, runtime):
        return IslandRead.unavailable(page_url, 'the reader result was denied by domain policy')
    return parse_islands(result, page_url=page_url)


def _project_accepted_page_title(content, original_title, runtime):
    """Protect a page title after admission, before its source budget clips it."""
    if not isinstance(original_title, str) or not isinstance(content, dict):
        return
    from lib.browser.content import clean_text
    from lib.browser.presentation import BrowserPresentation
    previous = clean_text(original_title[:512])
    if content.get('title') != previous:
        # A record/article title, rather than this page title, was selected.
        return
    projected = clean_text(BrowserPresentation(runtime.owner_user_id).text(original_title)[:512])
    if projected == previous:
        return
    evidence_json = getattr(content, 'evidence_json', '')
    if evidence_json:
        evidence = json.loads(evidence_json)
        if isinstance(evidence, dict) and evidence.get('title') == previous:
            evidence['title'] = projected
            content.evidence_json = json.dumps(evidence, ensure_ascii=False)
    content['title'] = projected


def _render_with_evidence(content):
    """Pass accepted content and canonical evidence intact to common L0."""
    from lib.browser.content import render_content
    body = render_content(content)
    evidence_json = getattr(content, 'evidence_json', '')
    if not evidence_json:
        return body
    from lib.tools.result_value import (CapturedToolResult, ResultPart,
                                        TrustedResultText)
    return TrustedResultText(body, projection_normalized=True,
                             source_omitted=getattr(content, 'source_omitted', False),
                             canonical=CapturedToolResult(
        (ResultPart('text', evidence_json),),
        source_coverage=(
            'partial'
            if (content.get('coverage') or {}).get('truncated') else 'complete'),
        retention_coverage='complete'))


def _read_app_state(fn_args, runtime):
    tab_id = fn_args.get('tabId')
    if tab_id is None:
        return 'Error: tabId is required.'
    params = {'tabId': int(tab_id)}
    if fn_args.get('depth'):
        params['depth'] = fn_args['depth']
    result, error = runtime.send('get_app_state', params, timeout=20)
    if error:
        return f'Error getting app state: {error}'
    if isinstance(result, dict):
        from lib.browser.presentation import BrowserPresentation
        presentation = BrowserPresentation(runtime.owner_user_id)
        projected = dict(result)
        global_vars = result.get('globalVars')
        if isinstance(global_vars, dict) and global_vars:
            projected['globalVars'] = {
                k: presentation.content(
                    json.dumps(v, ensure_ascii=False) if isinstance(v, (dict, list)) else str(v)
                )[:200]
                for k, v in list(global_vars.items())[:5]
            }
            projected['globalVarKeys'] = list(global_vars.keys())
        if result.get('vueError'):
            projected['vueError'] = presentation.text(str(result['vueError']))
        if result.get('chartError'):
            projected['chartError'] = presentation.text(str(result['chartError']))
        return str(_rust_bridge.call(
            'handlers_format_app_state', {'projected': projected}, sanitize=True,
        ))
    return json.dumps(result, ensure_ascii=False, indent=2)
