"""Unified page-reading handler and its internal representations (Rust-backed)."""

import json

from lib.browser import _rust_bridge
from lib.log import get_logger

logger = get_logger(__name__)


def _summarize_page(fn_args, runtime):
    tab_id = fn_args.get('tabId')
    if tab_id is None:
        return 'Error: tabId is required.'
    result, error = runtime.send('summarize_page', {'tabId': int(tab_id)}, timeout=15)
    if error:
        return f'Error summarizing page: {error}'
    from ._tabs import _result_url_allowed
    if not _result_url_allowed(result, runtime):
        return 'Error: browser summary result was denied by domain policy'
    if isinstance(result, dict):
        from lib.browser.presentation import BrowserPresentation
        pres = BrowserPresentation(runtime.owner_user_id)
        projected = {
            'title': pres.text(result.get('title', 'Untitled')), 'url': pres.url(result.get('url', '')),
            'framework': result.get('framework', 'Unknown'), 'canvasCount': result.get('canvasCount', 0),
            'svgCount': result.get('svgCount', 0), 'domElementCount': result.get('domElementCount', 0),
            'mainButtons': [{'text': pres.text(str(b.get('text', '(no text)'))), 'selector': pres.text(str(b.get('selector', '')))[:512]}
                            for b in (result.get('mainButtons') or [])[:10]],
            'mainLinks': [{'text': pres.text(str(lnk.get('text', '(no text)'))), 'href': pres.url(lnk.get('href', ''))}
                          for lnk in (result.get('mainLinks') or [])[:10]],
            'forms': [{'method': f.get('method', 'GET'), 'action': pres.url(f.get('action', '')), 'inputCount': f.get('inputCount', 0)}
                      for f in (result.get('forms') or [])],
            'tables': result.get('tables') or [], 'hasModal': bool(result.get('hasModal')),
        }
        return str(_rust_bridge.call('handlers_format_page_summary', {'projected': projected}, sanitize=True))
    return json.dumps(result, ensure_ascii=False, indent=2)


def _handle_read_page(fn_args, runtime):
    from lib.browser._resolve import resolve_work_tab
    from lib.browser.content_contract import ReadTarget
    from ._interact import _read_elements
    from ._tabs import _render_read_result, _result_url_allowed

    try:
        target = ReadTarget.from_value(fn_args.get('target'))
    except ValueError as exc:
        return f'Error: {exc}'
    tab_id = resolve_work_tab(fn_args, route_key=runtime.route_key, send=runtime.send)
    if tab_id is None:
        return 'Error: no tab to read. Pass tab_id, or call browser_list_tabs / browser_navigate first.'
    mode = str(fn_args.get('mode') or 'auto').lower()
    if mode == 'data':
        from lib.browser.content import collect_content, render_content
        from lib.browser.data_islands import render_islands_report, with_islands
        from lib.browser.protocol import BrowserCapability, BrowserUpgradeRequired, require_capabilities
        api_note = ''
        try:
            require_capabilities(runtime.client_id, [BrowserCapability.NETWORK_BODY])
        except BrowserUpgradeRequired as exc:
            api_note = f'Captured API data unavailable: browser extension upgrade required for captured API data; missing capabilities: {", ".join(exc.missing)}.'
        result, error = runtime.send('read_tab', {'tabId': int(tab_id), 'maxChars': 80_000}, timeout=30)
        if error:
            return f'Error reading page data from tab {tab_id}: {error}'
        if not _result_url_allowed(result, runtime):
            return 'Error: browser read result was denied by domain policy'
        if api_note:
            result = {k: v for k, v in result.items() if k not in ('network', 'networkResponses')}
        islands = _read_islands(tab_id, result, runtime)
        content = collect_content(with_islands(result, islands), owner_user_id=runtime.owner_user_id, target=target, representation='data')
        return '\n\n'.join(p for p in (render_content(content), api_note, render_islands_report(islands, content, target=target)) if p)
    if mode == 'elements':
        return _read_elements({'tabId': tab_id, 'viewport': fn_args.get('viewport', False), 'maxElements': fn_args.get('maxElements', 200)}, runtime)
    if mode == 'app_state':
        return _read_app_state({'tabId': tab_id, 'depth': fn_args.get('depth')}, runtime)
    if mode == 'media':
        from lib.browser.media import accept_media_inventory, media_inventory_script, render_media_inventory
        result, error = runtime.send('execute_js', {'tabId': int(tab_id), 'code': media_inventory_script()})
        if error:
            return f'Error reading media from tab {tab_id}: {error}'
        if isinstance(result, dict) and result.get('__error'):
            return f'Error reading media from tab {tab_id}: the inventory script failed on this page.'
        if not _result_url_allowed(result, runtime):
            return 'Error: browser read result was denied by domain policy'
        return render_media_inventory(accept_media_inventory(result, owner_user_id=runtime.owner_user_id), tab_id=tab_id)
    if mode not in ('auto', 'text'):
        return f"Error: unknown mode '{mode}' — use auto (default), text, data, elements, app_state, or media."

    result, error = runtime.send('read_tab', {'tabId': int(tab_id), 'selector': fn_args.get('selector'), 'maxChars': 80_000}, timeout=30)
    if error:
        return f'Error reading tab {tab_id}: {error}'
    if not _result_url_allowed(result, runtime):
        return 'Error: browser read result was denied by domain policy'
    if isinstance(result, dict) and not result.get('error') and not result.get('elements'):
        from lib.browser.content import collect_content, render_content
        if mode == 'text':
            result = {k: v for k, v in result.items() if k not in ('network', 'networkResponses', 'initialStatePayloads')}
        content = collect_content(result, owner_user_id=runtime.owner_user_id, target=target)
        islands = None
        if mode == 'auto' and content['status'] == 'unavailable' and not content['coverage']['stop_reason'].startswith('http_error_'):
            from lib.browser.data_islands import with_islands
            islands = _read_islands(tab_id, result, runtime)
            if islands.payloads:
                enriched = collect_content(with_islands(result, islands), owner_user_id=runtime.owner_user_id, target=target)
                if enriched['status'] != 'unavailable':
                    content = enriched
        _project_accepted_page_title(content, result.get('title'), runtime)
        if content['status'] in ('ok', 'partial', 'empty', 'blocked') or content['coverage']['stop_reason'].startswith('http_error_'):
            if content['status'] in ('ok', 'partial') and runtime.display_metadata is not None:
                runtime.display_metadata['url'] = content['url']
            return _render_with_evidence(content)
        body = render_content(content)
        islands_report = ''
        if islands is not None and islands.available and islands.found:
            from lib.browser.data_islands import render_islands_report
            islands_report = '\n\n' + render_islands_report(islands, content, target=target)
        page_text = collect_content(result, owner_user_id=runtime.owner_user_id)['content'] if target != ReadTarget() else ''
        if page_text:
            return str(_rust_bridge.call('handlers_format_target_miss', {
                'body': body, 'target_kind': target.kind, 'target_query': target.query,
                'page_text_len': len(page_text), 'islands_report': islands_report,
            }))
        from lib.browser.presentation import BrowserPresentation
        original_url = result.get('url', '')
        return str(_rust_bridge.call('handlers_format_sparse_diagnostic', {
            'body': body, 'summary': _summarize_page({'tabId': tab_id}, runtime), 'original_url': original_url,
            'shown_url': BrowserPresentation(runtime.owner_user_id).url(original_url),
            'page_text_len': len(page_text), 'islands_report': islands_report,
        }))
    if isinstance(result, dict) and isinstance(result.get('elements'), list) and runtime.display_metadata is not None:
        runtime.display_metadata['_filterOriginalUrl'] = result.get('url')
    return _render_read_result(result, tab_id, owner_user_id=runtime.owner_user_id)


def _read_islands(tab_id, page, runtime):
    from lib.browser.data_islands import IslandRead, data_islands_script, parse_islands
    from ._tabs import _result_url_allowed
    page_url = str(page.get('finalUrl') or page.get('url') or '')
    result, error = runtime.send('execute_js', {'tabId': int(tab_id), 'code': data_islands_script()})
    if error:
        return IslandRead.unavailable(page_url, f'reader command failed: {str(error)[:200]}')
    if not isinstance(result, dict) or result.get('__error') or not result.get('url'):
        return IslandRead.unavailable(page_url, 'the reader script returned no page result')
    if not _result_url_allowed(result, runtime):
        return IslandRead.unavailable(page_url, 'the reader result was denied by domain policy')
    return parse_islands(result, page_url=page_url)


def _project_accepted_page_title(content, original_title, runtime):
    if not isinstance(original_title, str) or not isinstance(content, dict):
        return
    from lib.browser.content import clean_text
    from lib.browser.presentation import BrowserPresentation
    previous = clean_text(original_title[:512])
    if content.get('title') != previous:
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
    from lib.browser.content import render_content, wrap_evidence_text
    return wrap_evidence_text(render_content(content), content)


def _read_app_state(fn_args, runtime):
    tab_id = fn_args.get('tabId')
    if tab_id is None:
        return 'Error: tabId is required.'
    result, error = runtime.send('get_app_state', {'tabId': int(tab_id), **({'depth': fn_args['depth']} if fn_args.get('depth') else {})}, timeout=20)
    if error:
        return f'Error getting app state: {error}'
    if isinstance(result, dict):
        from lib.browser.presentation import BrowserPresentation
        pres = BrowserPresentation(runtime.owner_user_id)
        projected = dict(result)
        global_vars = result.get('globalVars')
        if isinstance(global_vars, dict) and global_vars:
            projected['globalVars'] = {
                k: pres.content(json.dumps(v, ensure_ascii=False) if isinstance(v, (dict, list)) else str(v))[:200]
                for k, v in list(global_vars.items())[:5]
            }
            projected['globalVarKeys'] = list(global_vars.keys())
        for k in ('vueError', 'chartError'):
            if result.get(k):
                projected[k] = pres.text(str(result[k]))
        return str(_rust_bridge.call('handlers_format_app_state', {'projected': projected}, sanitize=True))
    return json.dumps(result, ensure_ascii=False, indent=2)
